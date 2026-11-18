use crate::{
    agent::{self, Control, Event as AgentEvent, Outcome},
    api,
    config::Config,
};
use anyhow::{bail, Result};
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute,
};
use ratatui::{
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap},
    DefaultTerminal, Frame,
};
use serde_json::Value;
use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle};

enum Update {
    Agent(u64, AgentEvent),
    Finished(u64, Outcome),
    Models(Result<Vec<String>, String>),
}

struct PendingApproval {
    token: u64,
    tool: String,
    target: String,
    preview: String,
    scroll: u16,
    max_scroll: u16,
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
    maas_profile: Config,
    mimo_profile: Config,
    maas_models: Vec<String>,
    mouse_capture: bool,
    copy_draw_pending: bool,
    selection: Option<(Position, Position)>,
    selection_buffer: Option<ratatui::buffer::Buffer>,
    screen_buffer: Option<ratatui::buffer::Buffer>,
    input: String,
    cursor: usize,
    input_history: Vec<String>,
    history_index: Option<usize>,
    input_draft: String,
    started_at: Instant,
    phase: Option<&'static str>,
    phase_at: Instant,
    run_at: Instant,
    context: Option<crate::usage::ContextInfo>,
    usage: crate::usage::Ledger,
    stats_open: bool,
    stats_scroll: u16,
    stats_max: u16,
    turns: Vec<Turn>,
    history: Vec<Value>,
    models: Vec<String>,
    picker: Option<ListState>,
    loading_models: bool,
    status: String,
    scroll_back: u16,
    max_scroll: u16,
    chat_area: Rect,
    tx: mpsc::UnboundedSender<Update>,
    generation: Option<JoinHandle<()>>,
    controls: Option<mpsc::UnboundedSender<Control>>,
    approval: Option<PendingApproval>,
    queued: std::collections::VecDeque<String>,
    stopping: bool,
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
        use clap::{CommandFactory, FromArgMatches};
        let maas_matches = Config::command().get_matches_from(["r-agent", "--provider", "maas"]);
        let mut maas_profile = Config::from_arg_matches(&maas_matches).unwrap();
        maas_profile.initialize(&maas_matches);
        let mimo_matches = Config::command().get_matches_from(["r-agent", "--provider", "mimo"]);
        let mut mimo_profile = Config::from_arg_matches(&mimo_matches).unwrap();
        mimo_profile.initialize(&mimo_matches);
        if config.provider == crate::config::Provider::Maas {
            maas_profile = config.clone();
        } else {
            mimo_profile = config.clone();
        }
        let maas_models = vec![maas_profile.model.clone()];
        Self {
            maas_profile,
            mimo_profile,
            maas_models,
            config,
            mouse_capture: true,
            copy_draw_pending: false,
            selection: None,
            selection_buffer: None,
            screen_buffer: None,
            input: String::new(),
            cursor: 0,
            input_history: Vec::new(),
            history_index: None,
            input_draft: String::new(),
            started_at: Instant::now(),
            phase: None,
            phase_at: Instant::now(),
            run_at: Instant::now(),
            context: None,
            usage: crate::usage::Ledger::default(),
            stats_open: false,
            stats_scroll: 0,
            stats_max: 0,
            turns: Vec::new(),
            history: Vec::new(),
            models: Vec::new(),
            picker: None,
            loading_models: false,
            status: "输入消息开始对话，/model 选择模型，/help 查看帮助".into(),
            scroll_back: 0,
            max_scroll: 0,
            chat_area: Rect::default(),
            tx,
            generation: None,
            controls: None,
            approval: None,
            queued: std::collections::VecDeque::new(),
            stopping: false,
            request_id: 0,
            exit_armed_at: None,
            model_task: None,
        }
    }

    fn scroll_chat(&mut self, lines: i16) {
        if self.stats_open {
            if lines > 0 {
                self.stats_scroll = self.stats_scroll.saturating_sub(lines as u16);
            } else {
                self.stats_scroll = self
                    .stats_scroll
                    .saturating_add(lines.unsigned_abs())
                    .min(self.stats_max);
            }
            return;
        }
        if let Some(approval) = &mut self.approval {
            if lines > 0 {
                approval.scroll = approval.scroll.saturating_sub(lines as u16);
            } else {
                approval.scroll = approval
                    .scroll
                    .saturating_add(lines.unsigned_abs())
                    .min(approval.max_scroll);
            }
            return;
        }
        if lines > 0 {
            self.scroll_back = self
                .scroll_back
                .saturating_add(lines as u16)
                .min(self.max_scroll);
        } else {
            self.scroll_back = self.scroll_back.saturating_sub(lines.unsigned_abs());
        }
    }

    fn reset_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.history_index = None;
        self.input_draft.clear();
    }

    fn insert_input(&mut self, text: &str) {
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn move_left(&mut self) {
        if let Some((index, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.cursor = index;
        }
    }

    fn move_right(&mut self) {
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn backspace(&mut self) {
        let end = self.cursor;
        self.move_left();
        self.input.drain(self.cursor..end);
    }

    fn kill_to_end(&mut self) {
        self.input.truncate(self.cursor);
    }

    fn input_view(&self, width: usize) -> (String, u16) {
        if width == 0 {
            return (String::new(), 0);
        }
        let mut start = self.cursor;
        let mut column = 0;
        for (index, ch) in self.input[..self.cursor].char_indices().rev() {
            let n = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if column + n >= width {
                break;
            }
            start = index;
            column += n;
        }
        let mut visible = String::new();
        let mut used = 0;
        for ch in self.input[start..].chars() {
            let n = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + n > width {
                break;
            }
            visible.push(ch);
            used += n;
        }
        (visible, column as u16)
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
        self.cursor = self.input.len();
    }

    fn input_title(&self, elapsed: Duration) -> String {
        if self.generation.is_some() {
            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let spinner = frames[(elapsed.as_millis() / 100) as usize % frames.len()];
            let phase = if self.approval.is_some() {
                "等待审批 [y/N]"
            } else if self.stopping {
                "正在停止"
            } else if let Some(phase) = self.phase {
                phase
            } else {
                match self.turns.last() {
                    Some(turn) if !turn.content.is_empty() => "正在回复",
                    Some(turn) if !turn.reasoning.is_empty() => "正在思考",
                    _ => "Agent 执行中",
                }
            };
            format!(" {spinner} {phase} · Enter steer · Esc 停止 ")
        } else {
            " 输入 · Enter 发送 · ↑↓ 历史输入 ".into()
        }
    }

    fn load_models(&mut self) {
        self.merge_provider_models();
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
                        if self.config.provider == crate::config::Provider::Maas {
                            self.maas_models = models.clone();
                            self.models = models;
                        } else {
                            self.models =
                                models.into_iter().map(|m| format!("MiMo · {m}")).collect();
                        }
                        self.merge_provider_models();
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
                    Err(error) => {
                        self.merge_provider_models();
                        self.status =
                            format!("读取模型失败：{error}；仍可选择已知模型，/model 可重试");
                    }
                }
            }
            Update::Agent(id, event) if self.generation.is_some() && id == self.request_id => {
                match event {
                    AgentEvent::Phase(label) => {
                        self.phase = Some(label);
                        self.phase_at = Instant::now();
                    }
                    AgentEvent::History(history) => self.history = history,
                    AgentEvent::Context(info) => self.context = Some(info),
                    AgentEvent::UsageStarted { step } => self.usage.start(id, step),
                    AgentEvent::Usage {
                        step,
                        usage,
                        finished,
                        complete,
                    } => self.usage.update(id, step, &usage, finished, complete),
                    AgentEvent::Content(text) => {
                        if let Some(turn) = self.turns.last_mut() {
                            turn.content.push_str(&text);
                        }
                    }
                    AgentEvent::Reasoning(text) => {
                        if let Some(turn) = self.turns.last_mut() {
                            turn.reasoning.push_str(&text);
                        }
                    }
                    AgentEvent::Reset => {
                        if let Some(turn) = self.turns.last_mut() {
                            turn.content.clear();
                            turn.reasoning.clear();
                        }
                    }
                    AgentEvent::Status(text) => {
                        if let Some(model) = text.strip_prefix("实际模型：") {
                            if let Some(turn) = self.turns.last_mut() {
                                turn.model = model.to_owned();
                            }
                        }
                        self.status = text.clone();
                        if text.starts_with("工具 ")
                            && (text.ends_with("· 完成") || text.ends_with("返回错误或拒绝"))
                            || text.contains("生成恢复")
                        {
                            if let Some(turn) = self.turns.last_mut() {
                                turn.note.push_str(&format!("{text}\n"));
                            }
                        }
                    }
                    AgentEvent::SteerApplied(text) => {
                        if let Some(turn) = self.turns.last_mut() {
                            turn.prompt.push_str(&format!("\n↳ steer: {text}"));
                        }
                        self.status = "已应用 steer，重新决策".into();
                    }
                    AgentEvent::Approval {
                        token,
                        tool,
                        target,
                        preview,
                    } => {
                        self.approval = Some(PendingApproval {
                            token,
                            tool,
                            target,
                            preview,
                            scroll: 0,
                            max_scroll: 0,
                        });
                        self.picker = None;
                        self.stats_open = false;
                        self.scroll_back = 0;
                        self.status =
                            "待审批 [y/N]：输入 y 后 Enter 执行；N/空 Enter 拒绝；其他文本为 steer"
                                .into();
                    }
                    AgentEvent::ApprovalClosed => self.approval = None,
                }
            }
            Update::Finished(id, outcome) if self.generation.is_some() && id == self.request_id => {
                self.generation = None;
                self.phase = None;
                self.controls = None;
                self.approval = None;
                self.stopping = false;
                self.history = outcome.history;
                for text in outcome.pending.into_iter().rev() {
                    self.queued.push_front(text);
                }
                self.status = if let Some(error) = outcome.error {
                    if let Some(turn) = self.turns.last_mut() {
                        turn.note.push_str(&format!("错误：{error}\n"));
                    }
                    format!("Agent 失败：{error}")
                } else if outcome.cancelled {
                    "已停止；实际工具执行记录已保留".into()
                } else {
                    "完成".into()
                };
                if let Some(next) = self.queued.pop_front() {
                    self.start(next);
                }
            }
            _ => {}
        }
    }

    /// 返回 true 表示退出。命令和普通 Prompt 在此分流。
    fn copy_selection(&mut self) -> Result<()> {
        use std::io::Write;
        use unicode_width::UnicodeWidthStr;
        let Some((a, b)) = self.selection else {
            return Ok(());
        };
        let Some(buffer) = &self.selection_buffer else {
            return Ok(());
        };
        let (a, b) = if (a.y, a.x) <= (b.y, b.x) {
            (a, b)
        } else {
            (b, a)
        };
        let mut lines = Vec::new();
        for y in a.y..=b.y {
            let mut line = String::new();
            let mut x = if y == a.y { a.x } else { self.chat_area.x + 1 };
            let end = if y == b.y {
                b.x.saturating_add(1)
            } else {
                self.chat_area.right().saturating_sub(1)
            };
            while x < end && buffer.area.contains(Position::new(x, y)) {
                let symbol = buffer[(x, y)].symbol();
                line.push_str(symbol);
                x = x.saturating_add(symbol.width().max(1) as u16);
            }
            lines.push(line.trim_end().to_owned());
        }
        let text = lines.join("\n");
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut encoded = String::new();
        for bytes in text.as_bytes().chunks(3) {
            let n = ((bytes[0] as u32) << 16)
                | ((bytes.get(1).copied().unwrap_or(0) as u32) << 8)
                | (bytes.get(2).copied().unwrap_or(0) as u32);
            encoded.push(alphabet[((n >> 18) & 63) as usize] as char);
            encoded.push(alphabet[((n >> 12) & 63) as usize] as char);
            encoded.push(if bytes.len() > 1 {
                alphabet[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            encoded.push(if bytes.len() > 2 {
                alphabet[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        let mut out = io::stdout();
        write!(out, "\x1b]52;c;{encoded}\x07")?;
        out.flush()?;
        Ok(())
    }

    fn toggle_mouse(&mut self) {
        self.selection = None;
        self.selection_buffer = None;
        let result = if self.mouse_capture {
            execute!(io::stdout(), DisableMouseCapture)
        } else {
            execute!(io::stdout(), EnableMouseCapture)
        };
        match result {
            Ok(()) => {
                self.mouse_capture = !self.mouse_capture;
                self.copy_draw_pending = true;
                self.status = if self.mouse_capture {
                    "应用鼠标模式：拖选高亮，松开复制；滚轮浏览；F2 原生鼠标".into()
                } else {
                    "复制模式：输出和输入框均可拖选 → 右键复制；F2 / Esc 返回（界面暂停刷新）"
                        .into()
                };
            }
            Err(error) => self.status = format!("切换鼠标模式失败：{error}"),
        }
    }

    fn submit(&mut self) -> bool {
        let input = self.input.trim().to_owned();
        if let Some(approval) = &self.approval {
            if input.is_empty() || matches!(input.to_ascii_lowercase().as_str(), "y" | "n") {
                if let Some(tx) = &self.controls {
                    let _ = tx.send(Control::Approve {
                        token: approval.token,
                        allow: input.eq_ignore_ascii_case("y"),
                    });
                }
                let allowed = input.eq_ignore_ascii_case("y");
                let label = format!(
                    "{} {} → {}",
                    approval.tool,
                    approval.target,
                    if allowed {
                        "已提交批准，等待执行结果"
                    } else {
                        "已拒绝"
                    }
                );
                if let Some(turn) = self.turns.last_mut() {
                    turn.note.push_str(&format!("{label}\n"));
                }
                self.approval = None;
                self.reset_input();
                self.status = label;
                return false;
            }
        }
        if input.is_empty() {
            return false;
        }
        if input == "/quit" || input == "/exit" {
            return true;
        }
        if input == "/model" {
            if self.approval.is_some() {
                self.status = "请先批准、拒绝，或 Esc 停止后再选择模型".into();
                self.reset_input();
                return false;
            }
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
        if input == "/usage" || input == "/context" || input == "/nodes" {
            if self.approval.is_some() {
                self.status = "请先处理当前审批，避免用量面板遮住待确认操作".into();
                self.reset_input();
                return false;
            }
            self.stats_open = !self.stats_open;
            self.stats_scroll = 0;
            self.picker = None;
            self.reset_input();
            return false;
        }
        if input == "/trace" {
            self.status = self.config.trace_file.as_ref().map_or("Trace 未开启；启动时加 --trace-file /tmp/r-agent.jsonl（正文另加 --trace-content）".into(),|p| format!("Trace: {}，正文记录={}",p.display(),self.config.trace_content));
            self.reset_input();
            return false;
        }
        if input == "/mouse" {
            self.toggle_mouse();
            self.reset_input();
            return false;
        }
        if input == "/help" {
            self.reset_input();
            self.status = "F2 鼠标模式 · /mouse 切换 · /nodes 模型健康 · /usage 上下文与用量 · /steer 文本 调整任务 · /next 文本 排队 · /read 路径 读取文件 · /model 选模型 · /clear 清空对话 · /quit 退出 · Ctrl+R 思考 · 滚轮/Shift+↑↓ 滚动 · Esc 停止".into();
            return false;
        }
        if self.generation.is_some() {
            if self.stopping {
                self.status = "正在停止，请稍候；执行结果会先保存".into();
                return false;
            }
            if input == "/clear" {
                self.status = "请先 Esc 停止当前任务，再清空上下文".into();
                return false;
            }
            if let Some(next) = input.strip_prefix("/next ") {
                self.queued.push_back(next.to_owned());
                self.status = format!("已排队 {} 个后续任务", self.queued.len());
            } else if let Some(tx) = &self.controls {
                let text = input.strip_prefix("/steer ").unwrap_or(&input).to_owned();
                if tx.send(Control::Steer(text.clone())).is_err() {
                    self.queued.push_front(text);
                    self.status = "上一轮已结束，输入已排队为后续任务".into();
                } else {
                    self.status = "steer 已提交，将中断过时生成或审批并重新决策".into();
                }
                self.approval = None;
            }
            self.remember_input(&input);
            self.reset_input();
            return false;
        }
        if input == "/clear" {
            self.reset_input();
            self.turns.clear();
            self.history.clear();
            self.request_id += 1; // New empty context; session usage remains in the ledger.
            self.context = None;
            self.stats_open = false;
            self.scroll_back = 0;
            self.status = "已清空对话".into();
            return false;
        }
        if input.starts_with('/')
            && !input.starts_with("/read ")
            && input.chars().skip(1).all(|c| c.is_ascii_alphabetic())
        {
            self.status = "未知命令，输入 /help 查看帮助".into();
            return false;
        }
        self.remember_input(&input);
        self.reset_input();
        self.start(input);
        false
    }

    fn remember_input(&mut self, input: &str) {
        if self.input_history.last().is_none_or(|p| p != input) {
            self.input_history.push(input.to_owned());
        }
    }

    fn start(&mut self, input: String) {
        self.phase = None;
        self.phase_at = Instant::now();
        self.run_at = Instant::now();
        self.context = None;
        self.stats_open = false;
        self.scroll_back = 0;
        self.stopping = false;
        self.turns.push(Turn {
            prompt: input.clone(),
            model: self.config.model.clone(),
            ..Turn::default()
        });
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        self.controls = Some(control_tx);
        let config = self.config.clone();
        let history = self.history.clone();
        let tx = self.tx.clone();
        self.request_id += 1;
        let id = self.request_id;
        self.status = "Agent 启动；继续输入可 steer，/next 文本 排队".into();
        self.generation = Some(tokio::spawn(async move {
            let outcome = agent::run(config, history, input, control_rx, |event| {
                let _ = tx.send(Update::Agent(id, event));
            })
            .await;
            let _ = tx.send(Update::Finished(id, outcome));
        }));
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
        if self.generation.is_some() {
            if let Some(tx) = &self.controls {
                let _ = tx.send(Control::Cancel);
            }
            self.stopping = true;
            self.approval = None;
            self.queued.clear();
            self.status = "正在停止；等待执行记录保存，不会回滚已经发生的变更".into();
        }
    }

    fn merge_provider_models(&mut self) {
        for id in [
            &self.mimo_profile.model.clone(),
            &"mimo-v2.6-pro".to_owned(),
            &"mimo-v2.6-flash".to_owned(),
        ] {
            let entry = format!("MiMo · {id}");
            if !self.models.contains(&entry) {
                self.models.push(entry);
            }
        }
        if self.config.provider == crate::config::Provider::Mimo {
            for id in &self.maas_models {
                let entry = format!("MaaS · {id}");
                if !self.models.contains(&entry) {
                    self.models.push(entry);
                }
            }
        }
    }

    fn select_model(&mut self) {
        if let Some(index) = self.picker.as_ref().and_then(ListState::selected) {
            if let Some(selected) = self.models.get(index).cloned() {
                let (provider, model) = if let Some(id) = selected.strip_prefix("MiMo · ") {
                    (crate::config::Provider::Mimo, id.to_owned())
                } else if let Some(id) = selected.strip_prefix("MaaS · ") {
                    (crate::config::Provider::Maas, id.to_owned())
                } else {
                    (self.config.provider, selected)
                };
                if self.generation.is_some() {
                    self.status = "请等待回复完成，或 Esc 关闭选择框后再 Esc 停止生成".into();
                    return;
                }
                if provider != self.config.provider {
                    if provider == crate::config::Provider::Mimo
                        && self.mimo_profile.api_key.is_none()
                    {
                        self.status = "请先设置 MIMO_API_KEY 并重启，再选择 MiMo 模型".into();
                        return;
                    }
                    if self.config.provider == crate::config::Provider::Maas {
                        self.maas_profile = self.config.clone();
                    } else {
                        self.mimo_profile = self.config.clone();
                    }
                    let profile = if provider == crate::config::Provider::Mimo {
                        &self.mimo_profile
                    } else {
                        &self.maas_profile
                    };
                    self.config.provider = provider;
                    self.config.base_url = profile.base_url.clone();
                    self.config.api_key = profile.api_key.clone();
                    self.config.fallback_models = profile.fallback_models.clone();
                    self.config.pool = profile.pool.clone();
                    self.config.context_window_tokens = None;
                    self.context = None;
                }
                if self.config.model != model {
                    self.config.context_window_tokens = None;
                    self.context = None;
                }
                self.config.model = model.clone();
                self.status = format!("已切换到 {model}，保留当前对话上下文");
                self.picker = None;
            }
        }
    }

    fn draw_stats(&mut self, frame: &mut Frame, area: Rect) {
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
            "/clear 清上下文但保留本进程实际用量，重启后清零。".into(),
        ]);
        let base = Style::new().fg(Color::White).bg(Color::Rgb(18, 18, 18));
        let block = Block::bordered()
            .style(base)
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

    fn draw_approval(&mut self, frame: &mut Frame, area: Rect) {
        let Some(approval) = &mut self.approval else {
            return;
        };
        frame.render_widget(Clear, area);
        let base = Style::new().fg(Color::White).bg(Color::Rgb(18, 18, 18));
        let block = Block::bordered()
            .style(base)
            .title_style(base)
            .border_type(ratatui::widgets::BorderType::Double)
            .border_style(base)
            .title(format!(
                " 需要你的确认 · {} · 尚未执行 [y/N] ",
                approval.tool
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let summary = Paragraph::new(vec![
            Line::from(format!("工具：{}", terminal_text(&approval.tool)))
                .white()
                .bold(),
            Line::from("状态：尚未执行，等待你的选择").white(),
            Line::from(format!("目标：{}", terminal_text(&approval.target))).white(),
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
                    Color::Cyan
                } else if line.starts_with('+') {
                    Color::Green
                } else if line.starts_with('-') {
                    Color::Red
                } else if line.starts_with("@@") {
                    Color::Cyan
                } else {
                    Color::White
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
                Line::from("y + Enter：批准一次    Enter / n + Enter：拒绝（默认）")
                    .white()
                    .bold(),
                Line::from(format!(
                    "详情 {}/{} · ↑↓ / PgUp/PgDn / 滚轮浏览 · 其他文字可 steer",
                    approval.scroll.saturating_add(1),
                    approval.max_scroll.saturating_add(1)
                ))
                .white(),
            ])
            .style(base),
            actions,
        );
    }

    fn draw_brand(&self, frame: &mut Frame, area: Rect) {
        let base = Style::new().fg(Color::White).bg(Color::Rgb(18, 18, 18));
        let accent = Color::Rgb(239, 173, 95);
        frame.render_widget(Block::new().style(base), area);
        if area.height < 3 {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" /\\_/\\ ", base.fg(accent).bold()),
                    Span::styled("r-agent", base.bold()),
                    Span::styled(format!(" · {}", terminal_text(&self.config.model)), base),
                ])),
                area,
            );
            return;
        }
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
        let dot = if self.generation.is_some() {
            Color::Yellow
        } else {
            accent
        };
        let lines = vec![
            Line::from(vec![
                Span::styled(format!(" {:<14}", mark[0]), base.fg(accent)),
                Span::styled("r-agent", base.bold()),
            ]),
            Line::from(vec![
                Span::styled(" (", base.fg(accent)),
                Span::styled("o Y o", base.fg(Color::Rgb(255, 239, 207))),
                Span::styled(format!("{:<8}", &mark[1][6..]), base.fg(accent)),
                Span::styled(
                    terminal_text(&self.config.model),
                    base.fg(Color::Rgb(190, 198, 207)),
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

    fn draw(&mut self, frame: &mut Frame) {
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
                                .set_bg(Color::Rgb(55, 85, 110))
                                .set_fg(Color::White);
                        }
                    }
                }
                return;
            }
            self.selection = None;
            self.selection_buffer = None;
        }
        let stats_height = if frame.area().height >= 22 {
            3
        } else if frame.area().height >= 14 {
            1
        } else {
            0
        };
        let header_height = if frame.area().height >= 16 && frame.area().width >= 48 {
            3
        } else {
            1
        };
        let [header, chat, stats, input, footer] = Layout::vertical([
            Constraint::Length(header_height),
            Constraint::Min(1),
            Constraint::Length(stats_height),
            Constraint::Length(3),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        self.draw_brand(frame, header);
        let mut lines = vec![];
        if self.turns.is_empty() {
            lines.push(Line::from(
                "欢迎使用内部 MaaS。输入消息后按 Enter 发送；执行中继续输入可 steer。",
            ));
            lines.push(Line::from(
                "输入 /model 打开模型选择；Ctrl+C 连按两次退出。",
            ));
        }
        for turn in &self.turns {
            lines.push(Line::from("你".green().bold()));
            lines.extend(turn.prompt.lines().map(|s| Line::from(terminal_text(s))));
            lines.push(Line::from(format!("助手 · {}", turn.model)).cyan().bold());
            if self.config.show_reasoning && !turn.reasoning.is_empty() {
                lines.push(Line::from("思考".yellow()));
                lines.extend(
                    turn.reasoning
                        .lines()
                        .map(|s| Line::from(terminal_text(s)).dark_gray()),
                );
            }
            lines.extend(turn.content.lines().map(|s| Line::from(terminal_text(s))));
            if !turn.note.is_empty() {
                lines.extend(
                    turn.note
                        .lines()
                        .map(|line| Line::from(terminal_text(line)).dark_gray()),
                );
            }
            lines.push(Line::from(""));
        }
        let paragraph =
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title(if self.scroll_back > 0 {
                    " 对话 · 已暂停跟随 · End 回到底部 "
                } else {
                    " 对话 · 滚轮 / Shift+↑↓ 滚动 "
                }));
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
            frame.render_widget(
                Paragraph::new(vec![
                    Line::from(context),
                    Line::from(format!("本次实际usage：{}", last.line())),
                    Line::from(format!(
                        "本轮 {} | 会话 {} · /usage 详情",
                        run.brief(),
                        session.brief()
                    )),
                ])
                .style(Style::new().fg(Color::White).bg(Color::Rgb(18, 18, 18))),
                stats,
            );
        }
        let width = input.width.saturating_sub(2) as usize;
        let (visible, cursor_column) = self.input_view(width);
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
            frame.set_cursor_position((input.x + 1 + cursor_column, input.y + 1));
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
                    "F2 原生拖选/右键复制 · /usage 用量 · /model 模型 · /clear 清空 · Ctrl+R 思考 · 滚轮/Shift+↑↓ 滚动 · Ctrl+C 连按两次退出",
                )
                .dark_gray(),
            ]),
            footer,
        );
        if let Some(state) = &mut self.picker {
            // Keep the brand visible even when the picker fills a short terminal.
            let area = Rect::new(
                frame.area().x,
                header.bottom(),
                frame.area().width,
                frame.area().bottom().saturating_sub(header.bottom()),
            );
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
        self.screen_buffer = Some(frame.buffer_mut().clone());
    }
}

fn terminal_text(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        ratatui::restore();
    }
}

pub async fn run(config: Config) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("TUI 需要交互终端；单次调用请使用 r-agent 'Prompt'");
    }
    let mut terminal = ratatui::try_init()?;
    let _restore = Restore;
    execute!(io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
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
        if app.mouse_capture || app.copy_draw_pending {
            terminal.draw(|f| app.draw(f))?;
            app.copy_draw_pending = false;
        }
        for _ in 0..256 {
            if !event::poll(Duration::ZERO)? {
                break;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if app.selection.is_some()
                        && key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        app.copy_selection()?;
                        continue;
                    }
                    if key.code == KeyCode::F(2) {
                        app.toggle_mouse();
                        continue;
                    }
                    if !app.mouse_capture {
                        if key.code == KeyCode::Esc {
                            app.toggle_mouse();
                        }
                        continue;
                    }
                    app.selection = None;
                    app.selection_buffer = None;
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
                            KeyCode::Char('a') if app.picker.is_none() => app.cursor = 0,
                            KeyCode::Char('e') if app.picker.is_none() => {
                                app.cursor = app.input.len()
                            }
                            KeyCode::Char('k') if app.picker.is_none() => app.kill_to_end(),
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
                            KeyCode::Esc if app.stats_open => app.stats_open = false,
                            KeyCode::Esc => app.cancel(),
                            KeyCode::Enter => {
                                if app.submit() {
                                    return Ok(());
                                }
                            }
                            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                                app.scroll_chat(3)
                            }
                            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                                app.scroll_chat(-3)
                            }
                            KeyCode::Up if app.approval.is_some() || app.stats_open => {
                                app.scroll_chat(1)
                            }
                            KeyCode::Down if app.approval.is_some() || app.stats_open => {
                                app.scroll_chat(-1)
                            }
                            KeyCode::Up => app.browse_input(true),
                            KeyCode::Down => app.browse_input(false),
                            KeyCode::Left => app.move_left(),
                            KeyCode::Right => app.move_right(),
                            KeyCode::Home if app.approval.is_some() => {
                                app.approval.as_mut().unwrap().scroll = 0;
                            }
                            KeyCode::Home => app.cursor = 0,
                            KeyCode::Backspace => app.backspace(),
                            KeyCode::Char(ch) => app.insert_input(&ch.to_string()),
                            KeyCode::PageUp => app.scroll_chat(10),
                            KeyCode::PageDown => app.scroll_chat(-10),
                            KeyCode::End if app.approval.is_some() => {
                                let approval = app.approval.as_mut().unwrap();
                                approval.scroll = approval.max_scroll;
                            }
                            KeyCode::End => {
                                app.cursor = app.input.len();
                                app.scroll_back = 0;
                            }
                            _ => {}
                        }
                    }
                }
                Event::Mouse(mouse)
                    if app.picker.is_none()
                        && app
                            .chat_area
                            .contains(Position::new(mouse.column, mouse.row)) =>
                {
                    match mouse.kind {
                        MouseEventKind::Down(event::MouseButton::Left) => {
                            let point = Position::new(mouse.column, mouse.row);
                            app.selection = Some((point, point));
                            app.selection_buffer = app.screen_buffer.clone();
                        }
                        MouseEventKind::Drag(event::MouseButton::Left) => {
                            if let Some((_, end)) = &mut app.selection {
                                *end = Position::new(mouse.column, mouse.row);
                            }
                        }
                        MouseEventKind::Up(event::MouseButton::Left) => {
                            app.copy_selection()?;
                        }
                        MouseEventKind::ScrollUp => {
                            app.selection = None;
                            app.selection_buffer = None;
                            app.scroll_chat(3);
                        }
                        MouseEventKind::ScrollDown => {
                            app.selection = None;
                            app.selection_buffer = None;
                            app.scroll_chat(-3);
                        }
                        _ => {}
                    }
                }
                Event::Paste(text) if app.picker.is_none() => {
                    app.exit_armed_at = None;
                    app.insert_input(&text.replace(['\r', '\n'], " "))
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
    use serde_json::json;

    fn app() -> App {
        let config = Config::parse_from(["r-agent"]);
        let (tx, _) = mpsc::unbounded_channel();
        App::new(config, tx)
    }

    fn screen_text(terminal: &Terminal<TestBackend>) -> String {
        use unicode_width::UnicodeWidthStr;
        let buffer = terminal.backend().buffer();
        let mut output = String::new();
        for y in 0..buffer.area.height {
            let mut x = 0;
            while x < buffer.area.width {
                let symbol = buffer[(x, y)].symbol();
                output.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            output.push('\n');
        }
        output
    }

    #[tokio::test]
    async fn context_and_actual_usage_are_visible_and_clear_keeps_session_totals() {
        let mut app = app();
        app.request_id = 7;
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.update(Update::Agent(
            7,
            AgentEvent::Context(crate::usage::ContextInfo {
                step: 1,
                bytes: 8192,
                messages: 4,
                max_output: 8192,
                window: None,
                excerpted: false,
            }),
        ));
        app.update(Update::Agent(7, AgentEvent::UsageStarted { step: 1 }));
        let usage = crate::usage::TokenUsage {
            input: Some(100),
            output: Some(20),
            reasoning: Some(5),
            cached: Some(40),
            total: Some(120),
        };
        for _ in 0..2 {
            app.update(Update::Agent(
                7,
                AgentEvent::Usage {
                    step: 1,
                    usage: usage.clone(),
                    finished: true,
                    complete: true,
                },
            ));
        }
        assert_eq!(app.usage.summary(None).known.input, Some(100));
        let mut terminal = Terminal::new(TestBackend::new(120, 28)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("上下文JSON 8.0/512 KiB"));
        assert!(screen.contains("本次实际usage"));
        app.input = "/usage".into();
        app.submit();
        terminal.draw(|f| app.draw(f)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("模型窗口：未知"));
        assert!(screen.contains("本次输入 tokens：100"));
        app.update(Update::Agent(
            7,
            AgentEvent::Approval {
                token: 1,
                tool: "http_get".into(),
                target: "http://localhost/".into(),
                preview: "GET http://localhost/".into(),
            },
        ));
        assert!(!app.stats_open, "usage details must not obscure approval");
        app.approval = None;
        app.generation.take().unwrap().abort();
        app.input = "/clear".into();
        app.submit();
        assert!(app.context.is_none());
        assert_eq!(app.usage.summary(None).known.input, Some(100));
        assert_eq!(app.usage.summary(Some(app.request_id)).requests, 0);
    }

    #[test]
    fn approval_panel_exposes_target_details_and_default_rejection_at_top() {
        let mut app = app();
        app.approval = Some(PendingApproval {
            token: 1,
            tool: "http_get".into(),
            target: "http://127.0.0.1:4188/".into(),
            preview: "GET http://127.0.0.1:4188/\n宿主回环网络；不跟随重定向".into(),
            scroll: 0,
            max_scroll: 0,
        });
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let screen = screen_text(&terminal);
        for expected in [
            "http_get",
            "http://127.0.0.1:4188/",
            "GET http://127.0.0.1:4188/",
            "尚未执行",
            "批准一次",
            "拒绝（默认）",
        ] {
            assert!(screen.contains(expected), "missing {expected}");
        }
        let approval = app.approval.as_mut().unwrap();
        approval.tool = "write_file".into();
        approval.target = "/tmp/example.txt".into();
        approval.preview = format!("--- /tmp/example.txt\n+++ /tmp/example.txt\n@@ -1,1 +1,1 @@\n-old\n+new\n{}\n+LAST_CHANGE", "context\n".repeat(100));
        terminal.draw(|f| app.draw(f)).unwrap();
        assert_eq!(app.approval.as_ref().unwrap().scroll, 0);
        app.scroll_chat(-i16::MAX);
        terminal.draw(|f| app.draw(f)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("+LAST_CHANGE"));
        assert!(screen.contains("拒绝（默认）"));
        app.scroll_chat(i16::MAX);
        assert_eq!(app.approval.as_ref().unwrap().scroll, 0);
        for (w, h) in [(40, 12), (20, 8), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
        }
    }

    #[tokio::test]
    async fn approval_defaults_to_no_and_binds_exact_token() {
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.controls = Some(tx);
        app.approval = Some(PendingApproval {
            token: 42,
            tool: "execute_shell".into(),
            target: "工作目录 /tmp/project".into(),
            preview: "printf hello".into(),
            scroll: 0,
            max_scroll: 0,
        });
        app.submit();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Control::Approve {
                token: 42,
                allow: false
            }
        ));
        assert!(app.approval.is_none());
    }

    #[tokio::test]
    async fn steer_uses_control_mailbox_and_closed_mailbox_queues_input() {
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.controls = Some(tx);
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.request_id = 7;
        app.input = "补充要求".into();
        app.submit();
        assert!(matches!(rx.try_recv().unwrap(), Control::Steer(text) if text == "补充要求"));
        assert_eq!(app.request_id, 7);
        drop(rx);
        app.input = "结束瞬间的新要求".into();
        app.submit();
        assert_eq!(app.queued.front().unwrap(), "结束瞬间的新要求");
        assert!(app.input.is_empty());
    }

    #[tokio::test]
    async fn ignores_old_run_events_and_keeps_observations_from_current_run() {
        let mut app = app();
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.request_id = 2;
        app.update(Update::Agent(
            1,
            AgentEvent::History(vec![json!({"stale":true})]),
        ));
        assert!(app.history.is_empty());
        app.update(Update::Agent(
            2,
            AgentEvent::History(vec![json!({"tool_result":"actual"})]),
        ));
        assert_eq!(app.history[0]["tool_result"], "actual");
    }

    #[test]
    fn scrolled_chat_stays_in_place_when_stream_grows() {
        let mut app = app();
        app.turns.push(Turn {
            content: (0..80).map(|i| format!("line {i}\n")).collect(),
            ..Turn::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        app.scroll_chat(10);
        terminal.draw(|f| app.draw(f)).unwrap();
        let offset = app.max_scroll - app.scroll_back;
        app.turns[0].content.push_str("new line\nnew line\n");
        terminal.draw(|f| app.draw(f)).unwrap();
        assert_eq!(app.max_scroll - app.scroll_back, offset);
        assert!(app.scroll_back > 10);
        app.scroll_chat(i16::MIN);
        assert_eq!(app.scroll_back, 0);
    }

    #[test]
    fn cursor_editing_preserves_utf8_and_kills_only_suffix() {
        let mut app = app();
        app.insert_input("你好abc");
        app.move_left();
        app.move_left();
        app.kill_to_end();
        assert_eq!(app.input, "你好a");
        app.cursor = 0; // Ctrl+A
        app.insert_input("前");
        app.move_right();
        app.backspace();
        assert_eq!(app.input, "前好a");
        let (visible, column) = app.input_view(4);
        assert_eq!(column, 2);
        assert!(visible.starts_with("前"));
        app.cursor = 0;
        app.kill_to_end();
        assert!(app.input.is_empty());
        app.backspace();
        assert_eq!(app.cursor, 0);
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
        assert!(first.contains("Agent 执行中"));
        assert_ne!(first, app.input_title(Duration::from_millis(100)));
        app.turns[0].reasoning = "思考".into();
        assert!(app.input_title(Duration::ZERO).contains("正在思考"));
        app.turns[0].content = "回复".into();
        assert!(app.input_title(Duration::ZERO).contains("正在回复"));
        app.update(Update::Agent(0, AgentEvent::Phase("工具执行")));
        app.phase_at = Instant::now() - Duration::from_secs(3);
        app.run_at = Instant::now() - Duration::from_secs(8);
        assert!(app.input_title(Duration::ZERO).contains("工具执行"));
        let backend = ratatui::backend::TestBackend::new(180, 35);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("阶段 3.") && screen.contains("本轮 8."));
        app.cancel();
        app.generation.take().unwrap().abort();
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
        assert!(app.stopping);
        assert!(app.exit_armed_at.is_none());
        app.generation.take().unwrap().abort();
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
