//! Markdown is a display projection only; session/history retain the original source.
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(super) struct Theme {
    pub text: Color,
    pub accent: Color,
    pub muted: Color,
    pub code: Color,
    pub code_background: Color,
}

#[derive(Clone)]
pub(super) struct Cache {
    source: String,
    width: u16,
    lines: Vec<Line<'static>>,
}
impl Cache {
    pub fn lines<'a>(
        cache: &'a mut Option<Self>,
        source: &str,
        width: u16,
        theme: Theme,
    ) -> &'a [Line<'static>] {
        if cache
            .as_ref()
            .is_none_or(|c| c.source != source || c.width != width)
        {
            *cache = Some(Self {
                source: source.into(),
                width,
                lines: render(source, width, theme),
            });
        }
        &cache.as_ref().expect("initialized cache").lines
    }
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
    cell: Vec<Span<'static>>,
}

struct Renderer {
    theme: Theme,
    width: usize,
    lines: Vec<Line<'static>>,
    line: Vec<Span<'static>>,
    style: Style,
    styles: Vec<Style>,
    lists: Vec<Option<u64>>,
    quotes: usize,
    code: bool,
    item_start: bool,
    links: Vec<(String, String)>,
    table: Option<Table>,
}

fn safe(text: &str) -> String {
    text.replace('\t', "    ")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}
fn cell_width(cell: &[Span<'_>]) -> usize {
    cell.iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}
fn cell_text(cell: &[Span<'_>]) -> String {
    cell.iter().map(|s| s.content.as_ref()).collect()
}

impl Renderer {
    fn flush(&mut self) {
        if !self.line.is_empty() {
            let style = if self.code {
                Style::new()
                    .fg(self.theme.text)
                    .bg(self.theme.code_background)
            } else {
                Style::new().fg(self.theme.text)
            };
            self.lines
                .push(Line::from(std::mem::take(&mut self.line)).style(style));
        }
        self.item_start = false;
    }
    fn gap(&mut self) {
        self.flush();
        if self.lines.last().is_some_and(|l| !l.spans.is_empty()) {
            self.lines.push(Line::default());
        }
    }
    fn prefix(&mut self) {
        if self.line.is_empty() {
            for _ in 0..self.quotes {
                self.line
                    .push(Span::styled("│ ", Style::new().fg(self.theme.muted)));
            }
            if self.code {
                self.line.push(Span::styled(
                    "│ ",
                    Style::new()
                        .fg(self.theme.muted)
                        .bg(self.theme.code_background),
                ));
            }
        }
    }
    fn push(&mut self, text: &str) {
        if let Some((_, label)) = self.links.last_mut() {
            label.push_str(text);
        }
        if let Some(table) = self.table.as_mut() {
            table
                .cell
                .push(Span::styled(safe(&text.replace('\n', " ")), self.style));
            return;
        }
        for piece in text.split_inclusive('\n') {
            self.prefix();
            let content = safe(piece);
            if !content.is_empty() {
                self.line.push(Span::styled(content, self.style));
            }
            if piece.ends_with('\n') {
                self.flush();
            }
        }
        self.item_start = false;
    }
    fn start(&mut self, tag: Tag<'_>) {
        self.styles.push(self.style);
        match tag {
            Tag::Paragraph => {
                if !self.item_start {
                    self.flush();
                }
            }
            Tag::Heading { level, .. } => {
                self.gap();
                self.style = self
                    .style
                    .fg(self.theme.accent)
                    .add_modifier(Modifier::BOLD);
                if level == HeadingLevel::H1 {
                    self.style = self.style.add_modifier(Modifier::UNDERLINED);
                }
            }
            Tag::Emphasis => self.style = self.style.add_modifier(Modifier::ITALIC),
            Tag::Strong => self.style = self.style.add_modifier(Modifier::BOLD),
            Tag::Strikethrough => self.style = self.style.add_modifier(Modifier::CROSSED_OUT),
            Tag::BlockQuote(_) => {
                self.flush();
                self.quotes += 1;
                self.style = self.style.fg(self.theme.muted);
            }
            Tag::List(start) => {
                self.flush();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let indent = "  ".repeat(self.lists.len().saturating_sub(1));
                let marker = match self.lists.last_mut() {
                    Some(Some(next)) => {
                        let marker = format!("{next}. ");
                        *next = next.saturating_add(1);
                        marker
                    }
                    _ => "- ".into(),
                };
                self.push(&format!("{indent}{marker}"));
                self.item_start = true;
            }
            Tag::CodeBlock(kind) => {
                self.gap();
                let language = match kind {
                    CodeBlockKind::Fenced(language) => safe(&language),
                    CodeBlockKind::Indented => String::new(),
                };
                self.lines.push(Line::styled(
                    format!(
                        "┌ {}",
                        if language.is_empty() {
                            "code"
                        } else {
                            &language
                        }
                    ),
                    Style::new().fg(self.theme.muted),
                ));
                self.code = true;
                self.style = self
                    .style
                    .fg(self.theme.text)
                    .bg(self.theme.code_background);
            }
            Tag::Link { dest_url, .. } => {
                self.links.push((safe(&dest_url), String::new()));
                self.style = self
                    .style
                    .fg(self.theme.accent)
                    .add_modifier(Modifier::UNDERLINED);
            }
            Tag::Image { dest_url, .. } => {
                self.push("图像：");
                self.links.push((safe(&dest_url), String::new()));
            }
            Tag::Table(alignments) => {
                self.gap();
                self.table = Some(Table {
                    alignments,
                    ..Table::default()
                });
            }
            Tag::TableHead => {
                self.style = self.style.add_modifier(Modifier::BOLD);
            }
            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.cell.clear();
                }
            }
            _ => {}
        }
    }
    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                if self.lists.is_empty() {
                    self.gap();
                }
            }
            TagEnd::Heading(_) => self.gap(),
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quotes = self.quotes.saturating_sub(1);
                self.gap();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.gap();
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::CodeBlock => {
                self.flush();
                self.code = false;
                self.lines
                    .push(Line::styled("└", Style::new().fg(self.theme.muted)));
                self.gap();
            }
            TagEnd::Link | TagEnd::Image => {
                if let Some((url, label)) = self.links.pop() {
                    if !url.is_empty() && url != label {
                        self.push(&format!(" ({url})"));
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.row.push(std::mem::take(&mut table.cell));
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.rows.push(std::mem::take(&mut table.row));
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.draw_table(table);
                }
                self.gap();
            }
            _ => {}
        }
        self.style = self
            .styles
            .pop()
            .unwrap_or_else(|| Style::new().fg(self.theme.text));
    }
    fn draw_table(&mut self, table: Table) {
        let columns = table.alignments.len();
        if columns == 0 {
            return;
        }
        let widths: Vec<_> = (0..columns)
            .map(|column| {
                table
                    .rows
                    .iter()
                    .filter_map(|row| row.get(column))
                    .map(|c| cell_width(c))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let total = widths.iter().sum::<usize>() + columns * 3 + 1;
        if total > self.width {
            // Stack fields instead of clipping wide tables; every value remains selectable.
            let headers = table.rows.first().cloned().unwrap_or_default();
            if table.rows.len() == 1 {
                for cell in headers {
                    self.lines.push(Line::from(cell));
                }
                return;
            }
            for row in table.rows.iter().skip(1) {
                for (column, cell) in row.iter().enumerate() {
                    let label = headers
                        .get(column)
                        .map(|h| cell_text(h))
                        .unwrap_or_else(|| (column + 1).to_string());
                    let mut spans = vec![Span::styled(
                        format!("{label}: "),
                        Style::new()
                            .fg(self.theme.accent)
                            .add_modifier(Modifier::BOLD),
                    )];
                    spans.extend(cell.iter().cloned());
                    self.lines.push(Line::from(spans));
                }
                self.gap();
            }
            return;
        }
        for (index, row) in table.rows.iter().enumerate() {
            let border = Style::new().fg(self.theme.muted);
            let mut spans = vec![Span::styled("│ ", border)];
            for (column, width) in widths.iter().enumerate() {
                let cell = row.get(column).cloned().unwrap_or_default();
                let padding = width.saturating_sub(cell_width(&cell));
                let left = match table.alignments[column] {
                    Alignment::Right => padding,
                    Alignment::Center => padding / 2,
                    _ => 0,
                };
                spans.push(Span::raw(" ".repeat(left)));
                spans.extend(cell);
                spans.push(Span::raw(" ".repeat(padding - left)));
                spans.push(Span::styled(
                    if column + 1 == columns {
                        " │"
                    } else {
                        " │ "
                    },
                    border,
                ));
            }
            self.lines.push(Line::from(spans));
            if index == 0 {
                let rule = widths
                    .iter()
                    .map(|w| "─".repeat(w + 2))
                    .collect::<Vec<_>>()
                    .join("┼");
                self.lines.push(Line::styled(format!("├{rule}┤"), border));
            }
        }
    }
}

pub(super) fn render(source: &str, width: u16, theme: Theme) -> Vec<Line<'static>> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut renderer = Renderer {
        theme,
        width: usize::from(width),
        lines: vec![],
        line: vec![],
        style: Style::new().fg(theme.text),
        styles: vec![],
        lists: vec![],
        quotes: 0,
        code: false,
        item_start: false,
        links: vec![],
        table: None,
    };
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(tag) => renderer.start(tag),
            Event::End(tag) => renderer.end(tag),
            Event::Text(text)
            | Event::Html(text)
            | Event::InlineHtml(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text) => renderer.push(&text),
            Event::Code(text) => {
                let previous = renderer.style;
                renderer.style = renderer.style.fg(theme.code).bg(theme.code_background);
                renderer.push(&text);
                renderer.style = previous;
            }
            Event::SoftBreak | Event::HardBreak => {
                if renderer.table.is_some() {
                    renderer.push(" ");
                } else {
                    renderer.flush();
                }
            }
            Event::Rule => {
                renderer.gap();
                renderer.lines.push(Line::styled(
                    "─".repeat(usize::from(width).clamp(1, 80)),
                    Style::new().fg(theme.muted),
                ));
                renderer.gap();
            }
            Event::TaskListMarker(done) => renderer.push(if done { "[x] " } else { "[ ] " }),
            Event::FootnoteReference(label) => renderer.push(&format!("[{label}]")),
        }
    }
    renderer.flush();
    while renderer.lines.last().is_some_and(|l| l.spans.is_empty()) {
        renderer.lines.pop();
    }
    renderer.lines
}

#[cfg(test)]
mod tests {
    use super::*;
    fn theme() -> Theme {
        Theme {
            text: Color::White,
            accent: Color::Cyan,
            muted: Color::Gray,
            code: Color::Yellow,
            code_background: Color::Black,
        }
    }
    fn text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| cell_text(&l.spans))
            .collect::<Vec<_>>()
            .join("\n")
    }
    #[test]
    fn semantic_styles_lists_quotes_and_links_replace_markers() {
        let lines=render("# 标题\n\n**bold *both*** and ~~gone~~ with `name_ref`\n\n- [x] done\n- pending\n\n3. third\n4. fourth\n\n> 引用\n\n[文档](https://example.com/docs)",80,theme());
        let display = text(&lines);
        assert!(display.contains("标题"));
        assert!(!display.contains("# 标题"));
        assert!(display.contains("bold both"));
        assert!(!display.contains("**"));
        assert!(display.contains("- [x] done"));
        assert!(display.contains("3. third"));
        assert!(display.contains("│ 引用"));
        assert!(display.contains("文档 (https://example.com/docs)"));
        let both = lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content == "both")
            .unwrap();
        assert!(both
            .style
            .add_modifier
            .contains(Modifier::BOLD | Modifier::ITALIC));
        let code = lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content == "name_ref")
            .unwrap();
        assert_eq!(code.style.bg, Some(Color::Black));
    }
    #[test]
    fn code_is_literal_and_unclosed_streaming_fences_keep_their_content() {
        let source = "```rust\n**literal**\n  let x = 1;\n\n\tvalue";
        let lines = render(source, 80, theme());
        let display = text(&lines);
        assert!(display.contains("┌ rust"));
        assert!(display.contains("**literal**"));
        assert!(display.contains("│   let x = 1;"));
        assert!(display.contains("│     value"));
        for (end, _) in source.char_indices() {
            let _ = render(&source[..end], 8, theme());
        }
        let literal = lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content == "**literal**")
            .unwrap();
        assert!(!literal.style.add_modifier.contains(Modifier::BOLD));
    }
    #[test]
    fn unicode_tables_align_and_narrow_windows_keep_every_field() {
        let source = "| 项目 | 得分 |\n|:---|---:|\n| 中文 | **2** |\n| Rust | 10 |";
        let wide = render(source, 40, theme());
        let display = text(&wide);
        assert!(display.contains("│"));
        assert!(display.contains("中文"));
        assert!(display.contains("   2"));
        let widths: Vec<_> = wide
            .iter()
            .filter(|l| !l.spans.is_empty())
            .map(|l| cell_width(&l.spans))
            .collect();
        assert!(widths.iter().all(|w| *w == widths[0]));
        let narrow = text(&render(source, 8, theme()));
        assert!(narrow.contains("项目: 中文"));
        assert!(narrow.contains("得分: 2"));
        assert!(narrow.contains("得分: 10"));
    }
    #[test]
    fn cache_tracks_same_length_replacements_and_resize_without_touching_source() {
        let mut cache = None;
        assert_eq!(
            text(Cache::lines(&mut cache, "**one**", 80, theme())),
            "one"
        );
        assert_eq!(
            text(Cache::lines(&mut cache, "**two**", 80, theme())),
            "two"
        );
        let source = "| 项目 | 值 |\n|---|---|\n| alpha | beta |".to_owned();
        assert!(text(Cache::lines(&mut cache, &source, 80, theme())).contains('│'));
        assert!(text(Cache::lines(&mut cache, &source, 5, theme())).contains("项目: alpha"));
        assert_eq!(source, "| 项目 | 值 |\n|---|---|\n| alpha | beta |");
        assert!(Cache::lines(&mut cache, "", 80, theme()).is_empty());
    }
    #[test]
    fn plain_line_breaks_survive_and_controls_never_reach_terminal_spans() {
        let source = (0..100)
            .map(|n| format!("LINE-{n:03}\n"))
            .collect::<String>();
        assert_eq!(render(&source, 80, theme()).len(), 100);
        let lines = render(
            "<b>literal</b>\n\n[link](https://example.com)\n\n```text\n\u{1b}[31m\tvalue\u{7}\n```",
            80,
            theme(),
        );
        assert!(text(&lines).contains("<b>literal</b>"));
        assert!(lines
            .iter()
            .flat_map(|l| &l.spans)
            .all(|span| !span.content.chars().any(char::is_control)));
    }
}
