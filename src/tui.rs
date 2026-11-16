use crate::{
    api::{self, Delta},
    config::Config,
};
use anyhow::{bail, Result};
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal, Frame,
};
use serde_json::{json, Value};
use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle};
use unicode_width::UnicodeWidthStr;

enum Update {
    Delta(u64, Delta),
    Finished(u64, Result<(), String>),
    Models(Result<Vec<String>, String>),
}

#[derive(Default)]
struct Turn {
    prompt: String,
    model: String,
    content: String,
    reasoning: String,
    note: String,
}

struct App {
    config: Config,
    input: String,
    input_history: Vec<String>,
    history_index: Option<usize>,
    input_draft: String,
    started_at: Instant,
    turns: Vec<Turn>,
    history: Vec<Value>,
    models: Vec<String>,
    picker: Option<ListState>,
    loading_models: bool,
    status: String,
    scroll_back: u16,
    tx: mpsc::UnboundedSender<Update>,
    generation: Option<JoinHandle<()>>,
    request_id: u64,
    exit_armed_at: Option<Instant>,
    model_task: Option<JoinHandle<()>>,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(job) = self.generation.take() {
            job.abort();
        }
        if let Some(job) = self.model_task.take() {
            job.abort();
        }
    }
}

impl App {
    fn new(config: Config, tx: mpsc::UnboundedSender<Update>) -> Self {
        Self {
            config,
            input: String::new(),
            input_history: Vec::new(),
            history_index: None,
            input_draft: String::new(),
            started_at: Instant::now(),
            turns: Vec::new(),
            history: Vec::new(),
            models: Vec::new(),
            picker: None,
            loading_models: false,
            status: "输入消息开始对话，/model 选择模型，/help 查看帮助".into(),
            scroll_back: 0,
            tx,
            generation: None,
            request_id: 0,
            exit_armed_at: None,
            model_task: None,
        }
    }

    fn reset_input(&mut self) {
        self.input.clear();
        self.history_index = None;
        self.input_draft.clear();
    }

    fn browse_input(&mut self, older: bool) {
        if self.input_history.is_empty() {
            return;
        }
        if older {
            let index = match self.history_index {
                Some(index) => index.saturating_sub(1),
                None => {
                    self.input_draft = self.input.clone();
                    self.input_history.len() - 1
                }
            };
            self.history_index = Some(index);
            self.input = self.input_history[index].clone();
        } else if let Some(index) = self.history_index {
            if index + 1 < self.input_history.len() {
                self.history_index = Some(index + 1);
                self.input = self.input_history[index + 1].clone();
            } else {
                self.history_index = None;
                self.input = std::mem::take(&mut self.input_draft);
            }
        }
    }

    fn input_title(&self, elapsed: Duration) -> String {
        if self.generation.is_some() {
            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let spinner = frames[(elapsed.as_millis() / 100) as usize % frames.len()];
            let phase = match self.turns.last() {
                Some(turn) if !turn.content.is_empty() => "正在回复",
                Some(turn) if !turn.reasoning.is_empty() => "正在思考",
                _ => "等待模型响应",
            };
            format!(" {spinner} {phase} · Esc 停止 · ↑↓ 历史输入 ")
        } else {
            " 输入 · Enter 发送 · ↑↓ 历史输入 ".into()
        }
    }

    fn load_models(&mut self) {
        if self.loading_models {
            return;
        }
        self.loading_models = true;
        self.status = "正在读取 /models …".into();
        let config = self.config.clone();
        let tx = self.tx.clone();
        self.model_task = Some(tokio::spawn(async move {
            let result = api::models(&config).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Update::Models(result));
        }));
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Models(result) => {
                self.loading_models = false;
                self.model_task = None;
                match result {
                    Ok(models) => {
                        self.models = models;
                        if let Some(state) = &mut self.picker {
                            state.select(Some(
                                self.models
                                    .iter()
                                    .position(|m| m == &self.config.model)
                                    .unwrap_or(0),
                            ));
                        }
                        self.status = format!("已加载 {} 个模型", self.models.len());
                    }
                    Err(error) => self.status = format!("读取模型失败：{error}；/model 可重试"),
                }
            }
            Update::Delta(id, delta) if self.generation.is_some() && id == self.request_id => {
                if let Some(turn) = self.turns.last_mut() {
                    match delta {
                        Delta::Content(text) => {
                            turn.content.push_str(&text);
                            self.status = "正在生成 … Esc 停止".into();
                        }
                        Delta::Reasoning(text) => {
                            turn.reasoning.push_str(&text);
                            self.status = "模型正在思考 … Ctrl+R 显示/隐藏思考".into();
                        }
                    }
                }
            }
            Update::Finished(id, result) if self.generation.is_some() && id == self.request_id => {
                self.generation = None;
                if let Some(turn) = self.turns.last_mut() {
                    match result {
                        Ok(()) => {
                            self.history
                                .push(json!({"role":"user", "content":turn.prompt}));
                            self.history
                                .push(json!({"role":"assistant", "content":turn.content}));
                            self.status = "完成".into();
                        }
                        Err(error) => {
                            turn.note = format!("生成失败：{error}");
                            self.status = "生成失败；本轮未加入上下文，可重新发送".into();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// 返回 true 表示退出。命令和普通 Prompt 在此分流。
    fn submit(&mut self) -> bool {
        let input = self.input.trim().to_owned();
        if input.is_empty() {
            return false;
        }
        if input == "/quit" || input == "/exit" {
            return true;
        }
        if input == "/model" {
            self.reset_input();
            let mut state = ListState::default();
            state.select(Some(
                self.models
                    .iter()
                    .position(|m| m == &self.config.model)
                    .unwrap_or(0),
            ));
            self.picker = Some(state);
            self.load_models();
            return false;
        }
        if input == "/help" {
            self.reset_input();
            self.status = "/model 选模型 · /clear 清空对话 · /quit 退出 · Ctrl+R 思考 · PgUp/PgDn 滚动 · Esc 停止".into();
            return false;
        }
        if self.generation.is_some() {
            self.status = "请等待当前回复完成，或按 Esc 停止".into();
            return false;
        }
        if input == "/clear" {
            self.reset_input();
            self.turns.clear();
            self.history.clear();
            self.scroll_back = 0;
            self.status = "已清空对话".into();
            return false;
        }
        if input.starts_with('/') {
            self.status = "未知命令，输入 /help 查看帮助".into();
            return false;
        }
        if self.input_history.last() != Some(&input) {
            self.input_history.push(input.clone());
        }
        self.reset_input();
        self.scroll_back = 0;
        self.turns.push(Turn {
            prompt: input.clone(),
            model: self.config.model.clone(),
            ..Turn::default()
        });
        let mut messages = self.history.clone();
        messages.push(json!({"role":"user", "content":input}));
        let config = self.config.clone();
        let tx = self.tx.clone();
        self.request_id += 1;
        let id = self.request_id;
        self.status = "等待模型响应 … Esc 停止".into();
        self.generation = Some(tokio::spawn(async move {
            let result = api::stream(&config, &messages, |delta| {
                tx.send(Update::Delta(id, delta))
                    .map_err(|_| anyhow::anyhow!("界面已关闭"))
            })
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Update::Finished(id, result));
        }));
        false
    }

    fn request_exit(&mut self, now: Instant) -> bool {
        if self.generation.is_some() {
            self.cancel();
            self.exit_armed_at = None;
            return false;
        }
        if self
            .exit_armed_at
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(2))
        {
            return true;
        }
        self.exit_armed_at = Some(now);
        false
    }

    fn cancel(&mut self) {
        if let Some(job) = self.generation.take() {
            job.abort();
            if let Some(turn) = self.turns.last_mut() {
                turn.note = "已停止；本轮未加入上下文".into();
            }
            self.status = "已停止生成".into();
        }
    }

    fn select_model(&mut self) {
        if let Some(index) = self.picker.as_ref().and_then(ListState::selected) {
            if let Some(model) = self.models.get(index) {
                if self.generation.is_some() {
                    self.status = "请等待回复完成，或 Esc 关闭选择框后再 Esc 停止生成".into();
                    return;
                }
                self.config.model = model.clone();
                self.status = format!("已切换到 {model}，保留当前对话上下文");
                self.picker = None;
            }
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [header, chat, input, footer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(3),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        frame.render_widget(
            Paragraph::new(format!(" r-agent  ·  {}", self.config.model))
                .style(Style::new().fg(Color::Cyan).bold()),
            header,
        );
        let mut lines = vec![];
        if self.turns.is_empty() {
            lines.push(Line::from("欢迎使用内部 MaaS。输入消息后按 Enter 发送。"));
            lines.push(Line::from(
                "输入 /model 打开模型选择；Ctrl+C 连按两次退出。",
            ));
        }
        for turn in &self.turns {
            lines.push(Line::from("你".green().bold()));
            lines.extend(turn.prompt.lines().map(|s| Line::from(s.to_owned())));
            lines.push(Line::from(format!("助手 · {}", turn.model)).cyan().bold());
            if self.config.show_reasoning && !turn.reasoning.is_empty() {
                lines.push(Line::from("思考".yellow()));
                lines.extend(
                    turn.reasoning
                        .lines()
                        .map(|s| Line::from(s.to_owned()).dark_gray()),
                );
            }
            lines.extend(turn.content.lines().map(|s| Line::from(s.to_owned())));
            if !turn.note.is_empty() {
                lines.push(Line::from(turn.note.clone()).red());
            }
            lines.push(Line::from(""));
        }
        let paragraph = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" 对话 "));
        let height = paragraph
            .line_count(chat.width.saturating_sub(2))
            .min(u16::MAX as usize) as u16;
        let max_scroll = height.saturating_sub(chat.height.saturating_sub(2));
        self.scroll_back = self.scroll_back.min(max_scroll);
        frame.render_widget(
            paragraph.scroll((max_scroll.saturating_sub(self.scroll_back), 0)),
            chat,
        );
        let width = input.width.saturating_sub(2) as usize;
        let mut visible = String::new();
        let mut used = 0;
        for ch in self.input.chars().rev() {
            let n = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + n >= width {
                break;
            }
            visible.insert(0, ch);
            used += n;
        }
        frame.render_widget(
            Paragraph::new(visible.as_str()).block(
                Block::bordered()
                    .title(self.input_title(self.started_at.elapsed()))
                    .border_style(Style::new().fg(if self.generation.is_some() {
                        Color::Yellow
                    } else {
                        Color::Cyan
                    })),
            ),
            input,
        );
        if self.picker.is_none() && input.width > 2 && input.height > 2 {
            frame.set_cursor_position((input.x + 1 + visible.width() as u16, input.y + 1));
        }
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(if self.exit_armed_at.is_some_and(|at| at.elapsed() < Duration::from_secs(2)) {
                        "再次按 Ctrl+C 退出（2 秒内）；其他按键取消，会话退出后不保存".to_owned()
                    } else { self.status.clone() }),
                Line::from(
                    "/model 模型 · /clear 清空 · Ctrl+R 思考 · PgUp/PgDn 滚动 · Ctrl+C 连按两次退出",
                )
                .dark_gray(),
            ]),
            footer,
        );
        if let Some(state) = &mut self.picker {
            let area = frame.area();
            let width = area.width.min(66);
            let height = area.height.min((self.models.len().max(1) + 4) as u16);
            let popup = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            frame.render_widget(Clear, popup);
            let items: Vec<ListItem> = if self.models.is_empty() {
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
            };
            let list = List::new(items)
                .block(Block::bordered().title(" 选择模型 · ↑↓ Enter · Esc 关闭 "))
                .highlight_style(Style::new().bg(Color::DarkGray).fg(Color::Cyan))
                .highlight_symbol("❯ ");
            frame.render_stateful_widget(list, popup, state);
        }
    }
}

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        ratatui::restore();
    }
}

pub async fn run(config: Config) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("TUI 需要交互终端；单次调用请使用 r-agent 'Prompt'");
    }
    let mut terminal = ratatui::try_init()?;
    let _restore = Restore;
    execute!(io::stdout(), EnableBracketedPaste)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new(config, tx);
    app.load_models();
    event_loop(&mut terminal, &mut app, &mut rx).await
}

async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<Update>,
) -> Result<()> {
    loop {
        for _ in 0..256 {
            match rx.try_recv() {
                Ok(update) => app.update(update),
                Err(_) => break,
            }
        }
        terminal.draw(|f| app.draw(f))?;
        if event::poll(Duration::ZERO)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c');
                    if !ctrl_c {
                        app.exit_armed_at = None;
                    }
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        match key.code {
                            KeyCode::Char('c') if key.kind == KeyEventKind::Press => {
                                if app.request_exit(Instant::now()) {
                                    return Ok(());
                                }
                            }
                            KeyCode::Char('d') => return Ok(()),
                            KeyCode::Char('r') => {
                                app.config.show_reasoning = !app.config.show_reasoning
                            }
                            KeyCode::Char('u') => app.reset_input(),
                            _ => {}
                        }
                    } else if app.picker.is_some() {
                        match key.code {
                            KeyCode::Esc => app.picker = None,
                            KeyCode::Up | KeyCode::Down if !app.models.is_empty() => {
                                let state = app.picker.as_mut().unwrap();
                                let current = state.selected().unwrap_or(0);
                                let len = app.models.len();
                                state.select(Some(if key.code == KeyCode::Down {
                                    (current + 1) % len
                                } else {
                                    (current + len - 1) % len
                                }));
                            }
                            KeyCode::Enter => app.select_model(),
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Esc => app.cancel(),
                            KeyCode::Enter => {
                                if app.submit() {
                                    return Ok(());
                                }
                            }
                            KeyCode::Up => app.browse_input(true),
                            KeyCode::Down => app.browse_input(false),
                            KeyCode::Backspace => {
                                app.input.pop();
                            }
                            KeyCode::Char(ch) => app.input.push(ch),
                            KeyCode::PageUp => app.scroll_back = app.scroll_back.saturating_add(10),
                            KeyCode::PageDown => {
                                app.scroll_back = app.scroll_back.saturating_sub(10)
                            }
                            KeyCode::End => app.scroll_back = 0,
                            _ => {}
                        }
                    }
                }
                Event::Paste(text) if app.picker.is_none() => {
                    app.exit_armed_at = None;
                    app.input.push_str(&text.replace(['\r', '\n'], " "))
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use ratatui::{backend::TestBackend, Terminal};

    fn app() -> App {
        let config = Config::parse_from(["r-agent"]);
        let (tx, _) = mpsc::unbounded_channel();
        App::new(config, tx)
    }

    #[test]
    fn input_history_preserves_draft_and_stops_at_oldest() {
        let mut app = app();
        app.input_history = vec!["第一条".into(), "第二条".into()];
        app.input = "未发送草稿".into();
        app.browse_input(true);
        assert_eq!(app.input, "第二条");
        app.browse_input(true);
        app.browse_input(true);
        assert_eq!(app.input, "第一条");
        app.input.push_str("编辑");
        app.browse_input(false);
        assert_eq!(app.input, "第二条");
        app.browse_input(false);
        assert_eq!(app.input, "未发送草稿");
        app.browse_input(false);
        assert_eq!(app.input, "未发送草稿");
        assert_eq!(app.input_history[0], "第一条");
        app.reset_input();
        assert!(app.history_index.is_none());
        assert!(app.input_draft.is_empty());
    }

    #[tokio::test]
    async fn input_spinner_animates_and_tracks_generation_phase() {
        let mut app = app();
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.turns.push(Turn::default());
        let first = app.input_title(Duration::ZERO);
        assert!(first.contains("等待模型响应"));
        assert_ne!(first, app.input_title(Duration::from_millis(100)));
        app.turns[0].reasoning = "思考".into();
        assert!(app.input_title(Duration::ZERO).contains("正在思考"));
        app.turns[0].content = "回复".into();
        assert!(app.input_title(Duration::ZERO).contains("正在回复"));
        app.cancel();
        assert!(app.input_title(Duration::ZERO).contains("Enter 发送"));
    }

    #[test]
    fn ctrl_c_requires_confirmation_within_two_seconds() {
        let mut app = app();
        let now = Instant::now();
        assert!(!app.request_exit(now));
        assert!(!app.request_exit(now + Duration::from_secs(3)));
        assert!(app.request_exit(now + Duration::from_secs(4)));
    }

    #[tokio::test]
    async fn ctrl_c_during_generation_only_cancels() {
        let mut app = app();
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.turns.push(Turn::default());
        let now = Instant::now();
        assert!(!app.request_exit(now));
        assert!(app.generation.is_none());
        assert!(app.exit_armed_at.is_none());
        assert!(!app.request_exit(now));
        assert!(app.request_exit(now));
    }

    #[test]
    fn picker_switches_model_and_keeps_history() {
        let mut app = app();
        app.models = vec!["first".into(), "second".into()];
        app.history.push(json!({"role":"user","content":"hello"}));
        let mut state = ListState::default();
        state.select(Some(1));
        app.picker = Some(state);
        app.select_model();
        assert_eq!(app.config.model, "second");
        assert_eq!(app.history.len(), 1);
        assert!(app.picker.is_none());
    }

    #[tokio::test]
    async fn cancelled_updates_cannot_corrupt_next_turn() {
        let mut app = app();
        app.request_id = 2;
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.turns.push(Turn::default());
        app.update(Update::Delta(1, Delta::Content("stale".into())));
        app.update(Update::Finished(1, Ok(())));
        assert!(app.generation.is_some());
        assert!(app.turns[0].content.is_empty());
        app.update(Update::Delta(2, Delta::Content("new".into())));
        app.update(Update::Finished(2, Ok(())));
        assert_eq!(app.turns[0].content, "new");
        assert_eq!(app.history.len(), 2);
    }

    #[test]
    fn draws_chinese_and_picker_at_small_sizes() {
        let mut app = app();
        app.input = "你好，模型".into();
        app.turns.push(Turn {
            prompt: "你好".into(),
            content: "这是流式回答".into(),
            ..Turn::default()
        });
        app.models = vec!["DeepSeek-V4-Flash".into()];
        for (w, h) in [(80, 24), (20, 8), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            app.picker = Some(ListState::default());
            terminal.draw(|f| app.draw(f)).unwrap();
            app.picker = None;
        }
    }
}
