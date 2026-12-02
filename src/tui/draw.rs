//! 渲染层：把 App 状态绘入 ratatui Frame（与输入/事件循环解耦）。
use super::*;
use ratatui::{
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, Paragraph, Wrap},
    Frame,
};

const NAVY: Color = Color::Rgb(250, 249, 246);
const PANEL: Color = Color::Rgb(242, 240, 235);
const CYAN: Color = Color::Rgb(38, 91, 82);
const DIM_CYAN: Color = Color::Rgb(119, 128, 120);
const CREAM: Color = Color::Rgb(49, 54, 50);
const ORANGE: Color = Color::Rgb(153, 91, 42);
const GREEN: Color = Color::Rgb(46, 115, 77);
const SPRITE: &[u8; 80 * 80 * 4] = include_bytes!("../../assets/corgi-terminal.rgba");

fn sprite_pixel(x: usize, y: usize) -> Color {
    let index = (y.min(79) * 80 + x.min(79)) * 4;
    let alpha = SPRITE[index + 3] as u16;
    let blend = |source: u8, background: u8| {
        ((source as u16 * alpha + background as u16 * (255 - alpha)) / 255) as u8
    };
    Color::Rgb(
        blend(SPRITE[index], 242),
        blend(SPRITE[index + 1], 240),
        blend(SPRITE[index + 2], 235),
    )
}

fn draw_corgi_sprite(frame: &mut Frame, area: Rect) {
    if area.width < 14 || area.height < 7 { return; }
    let width = area.width.saturating_sub(2).min(area.height.saturating_mul(2)).min(24);
    let height = width / 2;
    let left = area.x + area.width.saturating_sub(width) / 2;
    let top = area.y + area.height.saturating_sub(height) / 2;
    for row in 0..height {
        for column in 0..width {
            let x = column as usize * 80 / width as usize;
            let y1 = row as usize * 160 / width as usize;
            let y2 = (row as usize * 2 + 1) * 80 / (height as usize * 2);
            let a1 = SPRITE[(y1.min(79) * 80 + x) * 4 + 3];
            let a2 = SPRITE[(y2.min(79) * 80 + x) * 4 + 3];
            let cell = &mut frame.buffer_mut()[(left + column, top + row)];
            match (a1 >= 16, a2 >= 16) {
                (true, true) => { cell.set_symbol("▀").set_fg(sprite_pixel(x, y1)).set_bg(sprite_pixel(x, y2)); }
                (true, false) => { cell.set_symbol("▀").set_fg(sprite_pixel(x, y1)).set_bg(PANEL); }
                (false, true) => { cell.set_symbol("▄").set_fg(sprite_pixel(x, y2)).set_bg(PANEL); }
                (false, false) => { cell.set_symbol(" ").set_bg(PANEL); }
            }
        }
    }
}

impl App {
    pub(super) fn workspace_label(&self) -> String {
        self.config.workspace.canonicalize().ok()
            .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
            .or_else(|| self.config.workspace.file_name().map(|name| name.to_string_lossy().into_owned()))
            .unwrap_or_else(|| self.config.workspace.display().to_string())
    }

    fn draw_showcase_sidebar(&self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered()
            .title(" KORGI / SYSTEM ")
            .title_style(Style::new().fg(CYAN).bold())
            .border_style(Style::new().fg(DIM_CYAN))
            .style(Style::new().fg(CREAM).bg(PANEL));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 { return; }
        let info_height = inner.height.min(5);
        let welcome_height = if self.turns.is_empty() { 6 } else { 0 };
        let mascot_height = inner.height.saturating_sub(info_height + welcome_height + 7).clamp(7, 12);
        let [info, mascot, health, welcome] = Layout::vertical([
            Constraint::Length(info_height),
            Constraint::Length(mascot_height),
            Constraint::Min(0),
            Constraint::Length(welcome_height),
        ]).areas(inner);
        let state = if self.stopping { "STOPPING" } else if self.approval.is_some() { "APPROVAL" }
            else if self.generation.is_some() { "RUNNING" } else { "READY" };
        let project = self.workspace_label();
        let model = self.config.model.chars().take(info.width.saturating_sub(11) as usize).collect::<String>();
        let step = self.context.as_ref().map_or(0, |context| context.step);
        let lines = vec![
            Line::from(Span::styled(" ┌ PROJECT STATUS", Style::new().fg(CYAN).bold())),
            Line::from(vec![Span::styled(" │ REPO   ", Style::new().fg(DIM_CYAN)), Span::styled(project, Style::new().fg(CREAM))]),
            Line::from(vec![Span::styled(" │ MODEL  ", Style::new().fg(DIM_CYAN)), Span::styled(model, Style::new().fg(ORANGE))]),
            Line::from(vec![Span::styled(" │ STATE  ", Style::new().fg(DIM_CYAN)), Span::styled(state, Style::new().fg(if self.generation.is_some() { GREEN } else { CYAN }).bold())]),
            Line::from(vec![Span::styled(" └ STEPS  ", Style::new().fg(DIM_CYAN)), Span::styled(format!("{step}/{}", self.config.max_steps), Style::new().fg(CREAM))]),
        ];
        frame.render_widget(Paragraph::new(lines).style(Style::new().bg(PANEL)), info);
        draw_corgi_sprite(frame, mascot);
        let mut health_lines = vec![Line::from(Span::styled(" ┌ MaaS · 近24小时", Style::new().fg(CYAN).bold()))];
        if self.monitor_models.is_empty() {
            let message = self.monitor_error.as_deref().unwrap_or("正在读取监控数据…");
            health_lines.push(Line::from(format!(" │ {message}")));
        } else {
            for model in &self.monitor_models {
                let color = if model.availability >= 99.9 { GREEN } else { ORANGE };
                health_lines.push(Line::from(Span::styled(format!(" │ {}  {:.1}% · {:.0}ms", model.name, model.availability, model.latency_ms), Style::new().fg(color))));
            }
            if self.monitor_error.is_some() {
                health_lines.push(Line::from(Span::styled(" │ 更新失败，显示上次数据", Style::new().fg(ORANGE))));
            }
        }
        frame.render_widget(Paragraph::new(health_lines).style(Style::new().bg(PANEL)).wrap(Wrap { trim: false }), health);
        if welcome.height > 0 {
            let lines = vec![
                Line::from("➜ KORGI DEV TERMINAL").fg(CYAN),
                Line::from(format!("➜ workspace · {}", self.config.workspace.display())).fg(CREAM),
                Line::from(format!("➜ model · {} / {}", self.config.provider.label(), self.config.model)).fg(CREAM),
                Line::from("➜ tools · read / write / shell").fg(GREEN),
                Line::from("➜ 输入任务并按 Enter；/plan 创建执行图。").fg(CYAN),
                Line::from("➜ 输入 / 查看命令；执行中继续输入可调整任务。").fg(DIM_CYAN),
            ];
            frame.render_widget(Paragraph::new(lines).style(Style::new().bg(PANEL)).alignment(ratatui::layout::Alignment::Right), welcome);
        }
    }

    pub(super) fn draw_stats(&mut self, frame: &mut Frame, area: Rect) {
        frame.render_widget(Clear, area);
        let last = self
            .context
            .as_ref()
            .map(|c| self.usage.last(self.request_id, c.step))
            .unwrap_or_default();
        let run = self.usage.summary(Some(self.request_id));
        let session = self.usage.summary(None);
        let token = |value: Option<u64>| {
            value.map_or("未知（服务未报告）".into(), |n| n.to_string())
        };
        let mut lines = vec![format!("模型：{}", self.config.model)];
        match self.config.model_pool() {
            Ok(pool) => lines.extend(pool.summary()),
            Err(error) => lines.push(format!("模型健康配置错误：{error}")),
        }
        lines.push("路由按配置优先级；连续3次响应头/连接超时或5xx后冷却60s。".into());
        if let Some(context) = &self.context {
            lines.push(context.line());
            let window = context.window.map_or(
                "未知；可用 --context-window-tokens 配置确认过的上限".into(),
                |n| format!("配置上限 {n} tokens（不是自动检测值）"),
            );
            lines.push(format!("模型窗口：{window}"));
            if let (Some(input), Some(window)) = (last.input, context.window) {
                lines.push(format!(
                    "服务已报告输入 / 配置窗口：{input}/{window}（{:.1}%）",
                    input as f64 * 100. / window as f64
                ));
            }
        } else {
            lines.push(format!(
                "当前会话历史：{} 条；尚无本次请求上下文",
                self.history.len()
            ));
        }
        lines.extend([
            format!("本次输入 tokens：{}", token(last.input)),
            format!("本次输出 tokens：{}", token(last.output)),
            format!(
                "其中思考 tokens：{}（包含于输出，不重复相加）",
                token(last.reasoning)
            ),
            format!("其中缓存命中 tokens：{}（包含于输入）", token(last.cached)),
            format!("本次总 tokens：{}", token(last.total)),
            format!("本轮累计：{}", run.line()),
            format!("会话累计（跨任务/模型）：{}", session.line()),
            format!(
                "本轮完成请求 {}/{}，完整usage {}/{}；会话完成 {}/{}",
                run.finished,
                run.requests,
                run.complete,
                run.requests,
                session.finished,
                session.requests
            ),
            "≥ 表示已知下界；中断、缺失用量均不记作 0。".into(),
            "上下文JSON字节不是token数，也不是模型窗口上限。".into(),
        ]);
        let base = Style::new().fg(CREAM).bg(PANEL);
        let block = Block::bordered()
            .style(base)
            .border_style(Style::new().fg(CYAN))
            .title_style(Style::new().fg(CYAN).bold())
            .title(" 模型健康 · 上下文与实际用量 · ↑↓/滚轮滚动 · Esc 返回 ");
        let inner = block.inner(area);
        let paragraph = Paragraph::new(lines.join("\n"))
            .style(base)
            .wrap(Wrap { trim: false });
        self.stats_max = (paragraph.line_count(inner.width).min(u16::MAX as usize) as u16)
            .saturating_sub(inner.height);
        self.stats_scroll = self.stats_scroll.min(self.stats_max);
        frame.render_widget(block, area);
        frame.render_widget(paragraph.scroll((self.stats_scroll, 0)), inner);
    }

    pub(super) fn draw_approval(&mut self, frame: &mut Frame, area: Rect) {
        let Some(approval) = &mut self.approval else {
            return;
        };
        frame.render_widget(Clear, area);
        let base = Style::new().fg(CREAM).bg(PANEL);
        let block = Block::bordered()
            .style(base)
            .title_style(Style::new().fg(ORANGE).bg(PANEL).bold())
            .border_type(ratatui::widgets::BorderType::Double)
            .border_style(Style::new().fg(ORANGE))
            .title(format!(
                " 需要你的确认 · {} · 尚未执行 [y/N] ",
                approval.tool
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let summary = Paragraph::new(vec![
            Line::from(format!("工具：{}", terminal_text(&approval.tool)))
                .fg(CREAM)
                .bold(),
            Line::from("状态：尚未执行，等待你的选择").fg(CREAM),
            Line::from(format!("目标：{}", terminal_text(&approval.target))).fg(CREAM),
        ])
        .style(base)
        .wrap(Wrap { trim: false });
        let summary_height = summary.line_count(inner.width).min(5) as u16;
        let [header, details, actions] = Layout::vertical([
            Constraint::Length(summary_height),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .areas(inner);
        frame.render_widget(summary, header);
        let lines: Vec<Line> = approval
            .preview
            .lines()
            .map(|line| {
                let color = if line.starts_with("+++") || line.starts_with("---") {
                    CYAN
                } else if line.starts_with('+') {
                    GREEN
                } else if line.starts_with('-') {
                    Color::Rgb(160, 62, 55)
                } else if line.starts_with("@@") {
                    CYAN
                } else {
                    CREAM
                };
                Line::from(terminal_text(line)).style(Style::new().fg(color))
            })
            .collect();
        let paragraph = Paragraph::new(lines).style(base).wrap(Wrap { trim: false });
        let line_count = paragraph.line_count(details.width).min(u16::MAX as usize) as u16;
        approval.max_scroll = line_count.saturating_sub(details.height);
        approval.scroll = approval.scroll.min(approval.max_scroll);
        frame.render_widget(paragraph.scroll((approval.scroll, 0)), details);
        frame.render_widget(
            Paragraph::new(vec![
                Line::from("y 批准一次 · Enter/n 拒绝（默认）")
                    .fg(CREAM)
                    .bold(),
                Line::from(format!(
                    "详情 {}/{} · ↑↓ / PgUp/PgDn / 滚轮浏览 · 其他文字可 steer",
                    approval.scroll.saturating_add(1),
                    approval.max_scroll.saturating_add(1)
                ))
                .fg(CREAM),
            ])
            .style(base),
            actions,
        );
    }

    pub(super) fn draw_brand(&self, frame: &mut Frame, area: Rect) {
        let base = Style::new().fg(CREAM).bg(NAVY);
        let accent = ORANGE;
        if area.height < 3 {
            let bar = Style::new().fg(NAVY).bg(CYAN);
            frame.render_widget(Block::new().style(bar), area);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" ▣ KORGI / R-AGENT ", bar.bold()),
                    Span::styled(" ◈ ", bar),
                    Span::styled(terminal_text(&self.config.model), bar.bold()),
                    Span::styled(if self.generation.is_some() { "  ● LIVE" } else { "  ● READY" }, bar.bold()),
                ])).style(bar),
                area,
            );
            return;
        }
        frame.render_widget(Block::new().style(base), area);
        // Upright ears, cream muzzle, long body and short legs; ordinary terminal cells.
        let mark = [r" /\_/\_____", r"(o Y o)   \", r" /_|___|_\_/"];
        let state = if self.stopping {
            "停止中"
        } else if self.approval.is_some() {
            "等待确认"
        } else if self.generation.is_some() {
            "运行中"
        } else {
            "就绪"
        };
        let dot = if self.generation.is_some() { GREEN } else { accent };
        let lines = vec![
            Line::from(vec![
                Span::styled(format!(" {:<14}", mark[0]), base.fg(accent)),
                Span::styled("r-agent", base.bold()),
            ]),
            Line::from(vec![
                Span::styled(" (", base.fg(accent)),
                Span::styled("o Y o", base.fg(CREAM)),
                Span::styled(format!("{:<8}", &mark[1][6..]), base.fg(accent)),
                Span::styled(
                    terminal_text(&self.config.model),
                    base.fg(DIM_CYAN),
                ),
            ]),
            Line::from(vec![
                Span::styled(format!(" {:<14}", mark[2]), base.fg(accent)),
                Span::styled("● ", base.fg(dot)),
                Span::styled(state, base),
            ]),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }

    pub(super) fn draw(&mut self, frame: &mut Frame) {
        if let (Some((a, b)), Some(buffer)) = (self.selection, self.selection_buffer.as_ref()) {
            if buffer.area == frame.area() {
                *frame.buffer_mut() = buffer.clone();
                let (a, b) = if (a.y, a.x) <= (b.y, b.x) {
                    (a, b)
                } else {
                    (b, a)
                };
                for y in a.y..=b.y {
                    let start = if y == a.y { a.x } else { self.chat_area.x + 1 };
                    let end = if y == b.y {
                        b.x.saturating_add(1)
                    } else {
                        self.chat_area.right().saturating_sub(1)
                    };
                    for x in start..end {
                        if frame.area().contains(Position::new(x, y)) {
                            frame.buffer_mut()[(x, y)]
                                .set_bg(Color::Rgb(220, 231, 225))
                                .set_fg(CREAM);
                        }
                    }
                }
                if let Some(menu) = self.copy_menu {
                    frame.render_widget(Clear, menu);
                    frame.render_widget(
                        Paragraph::new(" 复制选中内容 ").style(Style::new().fg(CREAM).bg(PANEL))
                            .block(Block::bordered().title(" 操作 ").border_style(Style::new().fg(CYAN)).style(Style::new().bg(PANEL))),
                        menu,
                    );
                }
                return;
            }
            self.selection = None;
            self.selection_buffer = None;
        }
        let showcase = frame.area().width >= 78 && frame.area().height >= 23;
        let stats_height = if showcase {
            1
        } else if frame.area().height >= 22 {
            3
        } else if frame.area().height >= 14 {
            1
        } else {
            0
        };
        let header_height = if showcase {
            1
        } else if frame.area().height >= 16 && frame.area().width >= 48 {
            3
        } else {
            1
        };
        let [header, body, stats, input, footer] = Layout::vertical([
            Constraint::Length(header_height),
            Constraint::Min(1),
            Constraint::Length(stats_height),
            Constraint::Length(3),
            Constraint::Length(if showcase { 1 } else { 2 }),
        ])
        .areas(frame.area());
        self.draw_brand(frame, header);
        let chat = if showcase {
            let sidebar_width = (body.width * 34 / 100).clamp(28, 42);
            let [output, sidebar] = Layout::horizontal([
                Constraint::Min(1),
                Constraint::Length(sidebar_width),
            ]).areas(body);
            self.draw_showcase_sidebar(frame, sidebar);
            output
        } else {
            body
        };
        let mut lines = vec![];
        for turn in &mut self.turns {
            lines.push(Line::from("➜ YOU".to_owned()).style(Style::new().fg(GREEN).bold()));
            lines.extend(turn.prompt.lines().map(|s| Line::from(terminal_text(s)).style(Style::new().fg(CREAM))));
            lines.push(Line::from(format!("◆ AGENT · {}", turn.model)).style(Style::new().fg(CYAN).bold()));
            if self.config.show_reasoning && !turn.reasoning.is_empty() {
                lines.push(Line::from("思考").fg(ORANGE));
                lines.extend(
                    turn.reasoning
                        .lines()
                        .map(|s| Line::from(terminal_text(s)).fg(DIM_CYAN)),
                );
            }
            // Tool output is historical evidence for this turn. Render it before the
            // answer so bottom-follow lands on the deliverable instead of a stale,
            // potentially very large Shell transcript.
            if !turn.tool_output.is_empty() {
                lines.push(Line::from("工具实时输出").fg(ORANGE));
                lines.extend(turn.tool_output.lines().map(|line| Line::from(terminal_text(line)).fg(DIM_CYAN)));
            }
            if !turn.note.is_empty() {
                lines.extend(
                    turn.note
                        .lines()
                        .map(|line| Line::from(terminal_text(line)).fg(DIM_CYAN)),
                );
            }
            lines.extend(super::markdown::Cache::lines(
                &mut turn.markdown_cache, &turn.content, chat.width.saturating_sub(2),
                super::markdown::Theme { text: CREAM, accent: CYAN, muted: DIM_CYAN, code: ORANGE, code_background: PANEL },
            ).iter().cloned());
            lines.push(Line::from(""));
        }
        let paragraph =
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title(if self.scroll_back > 0 {
                    " TERMINAL OUTPUT · 已暂停跟随 · End 回到底部 "
                } else {
                    " TERMINAL OUTPUT · LIVE "
                }).title_style(Style::new().fg(CYAN).bold())
                .border_style(Style::new().fg(DIM_CYAN))
                .style(Style::new().bg(NAVY).fg(CREAM)));
        let height = paragraph
            .line_count(chat.width.saturating_sub(2))
            .min(u16::MAX as usize) as u16;
        let max_scroll = height.saturating_sub(chat.height.saturating_sub(2));
        if self.scroll_back > 0 {
            let offset = self.max_scroll.saturating_sub(self.scroll_back);
            self.scroll_back = max_scroll.saturating_sub(offset.min(max_scroll));
        }
        self.max_scroll = max_scroll;
        self.chat_area = chat;
        frame.render_widget(
            paragraph.scroll((max_scroll.saturating_sub(self.scroll_back), 0)),
            chat,
        );
        if self.approval.is_some() {
            self.draw_approval(frame, chat);
        } else if self.stats_open {
            self.draw_stats(frame, chat);
        }
        if stats_height > 0 {
            let context = self.context.as_ref().map_or(
                "上下文：尚未构建请求 · /usage 查看实际用量".into(),
                |c| c.line(),
            );
            let last = self
                .context
                .as_ref()
                .map(|c| self.usage.last(self.request_id, c.step))
                .unwrap_or_default();
            let run = self.usage.summary(Some(self.request_id));
            let session = self.usage.summary(None);
            let status_lines = if showcase {
                vec![Line::from(vec![
                    Span::styled(" ◈ SYSTEM ", Style::new().fg(CYAN).bold()),
                    Span::styled(format!("{context}  ·  本次实际usage：{}  ·  /usage", last.line()), Style::new().fg(CREAM)),
                ])]
            } else {
                vec![
                    Line::from(context),
                    Line::from(format!("本次实际usage：{}", last.line())),
                    Line::from(format!("本轮 {} | 会话 {} · /usage 详情", run.brief(), session.brief())),
                ]
            };
            frame.render_widget(Paragraph::new(status_lines).style(Style::new().fg(CREAM).bg(PANEL)), stats);
        }
        let width = input.width as usize;
        let (visible, cursor_column) = self.input_view(width);
        frame.render_widget(
            Paragraph::new(visible.as_str()).style(Style::new().fg(CREAM).bg(NAVY)).block(
                Block::new().borders(ratatui::widgets::Borders::TOP | ratatui::widgets::Borders::BOTTOM)
                    .title(self.input_title(self.started_at.elapsed()))
                    .title_style(Style::new().fg(CYAN).bold())
                    .border_style(Style::new().fg(if self.generation.is_some() {
                        ORANGE
                    } else {
                        DIM_CYAN
                    }))
                    .style(Style::new().bg(NAVY)),
            ),
            input,
        );
        if self.picker.is_none() && input.width > 2 && input.height > 2 {
            frame.set_cursor_position((input.x + cursor_column, input.y + 1));
        }
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(if self.exit_armed_at.is_some_and(|at| at.elapsed() < Duration::from_secs(2)) {
                        "再次按 Ctrl+C 退出（2 秒内）；其他按键取消，会话退出后不保存".to_owned()
                    } else if self.generation.is_some() {
                        format!("决策 {}/{} · {} · 阶段 {:.1}s · 本轮 {:.1}s · {}",
                            self.context.as_ref().map_or(0, |c| c.step), self.config.max_steps,
                            self.phase.unwrap_or("启动中"), self.phase_at.elapsed().as_secs_f64(),
                            self.run_at.elapsed().as_secs_f64(), self.status)
                    } else { self.status.clone() }),
                Line::from(
                    "左侧拖选 → 右键复制 · Ctrl+R 思考 · Shift+↑↓ 滚动 · Ctrl+C 连按两次退出",
                )
                .fg(DIM_CYAN),
            ]).style(Style::new().fg(CYAN).bg(NAVY)),
            footer,
        );
        let command_matches=self.command_matches();
        if let Some(state) = &mut self.picker {
            // Keep the brand visible even when the picker fills a short terminal.
            let area = Rect::new(
                frame.area().x,
                header.bottom(),
                frame.area().width,
                frame.area().bottom().saturating_sub(header.bottom()),
            );
            let width = area.width.min(66);
            let (items, title): (Vec<ListItem>, &str) = match self.picker_kind {
                PickerKind::Commands => (
                    command_matches.into_iter().map(ListItem::new).collect(),
                    " 命令 · ↑↓ 选择 · Tab 补全 · Enter 执行 · Esc 关闭 ",
                ),
                PickerKind::AutopilotModels => (
                    self.models.iter().map(|m| ListItem::new(format!("{} {m}", if self.auto_model_selection.contains(m) { "[x]" } else { "[ ]" }))).collect(),
                    " Autopilot 模型 · Space 勾选 · Enter 启动 · Esc 返回 ",
                ),
                PickerKind::Sessions => (
                    self.session_choices.iter().map(|s| ListItem::new(format!("{}  {}  {}", s.updated_label(), s.id, s.title()))).collect(),
                    " 恢复会话 · ↑↓ Enter · Esc 关闭 ",
                ),
                PickerKind::Models => (
                    if self.models.is_empty() {
                        vec![ListItem::new(if self.loading_models {
                            "正在加载 …"
                        } else {
                            "加载失败，Esc 关闭后 /model 重试"
                        })]
                    } else {
                        self.models
                            .iter()
                            .map(|m| {
                                ListItem::new(format!(
                                    "{} {m}",
                                    if m == &self.config.model { "●" } else { " " }
                                ))
                            })
                            .collect()
                    },
                    " 选择模型 · ↑↓ Enter · Esc 关闭 ",
                ),
            };
            let height = area.height.min((items.len().max(1) + 4) as u16);
            let popup = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            frame.render_widget(Clear, popup);
            let list = List::new(items)
                .block(Block::bordered().title(title).border_style(Style::new().fg(CYAN)).style(Style::new().bg(PANEL).fg(CREAM)))
                .highlight_style(Style::new().bg(Color::Rgb(220, 231, 225)).fg(CREAM).bold())
                .highlight_symbol("❯ ");
            frame.render_stateful_widget(list, popup, state);
        }
        self.screen_buffer = Some(frame.buffer_mut().clone());
    }
}
