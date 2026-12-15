use crate::tools::requires_manual_approval;
#[cfg(test)]
use crate::engine::incomplete_autopilot_result;
use crate::{
    agent::{self, Control, Event as AgentEvent, Outcome},
    api,
    config::Config,
    message::Message,
    session::{DisplayTurn, Session},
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
    layout::{Position, Rect},
    widgets::ListState,
    DefaultTerminal,
};
use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle};

mod draw;
mod markdown;

enum Update {
    Agent(u64, AgentEvent),
    Finished(u64, Outcome),
    Models(Result<Vec<String>, String>),
    Monitor(Result<Vec<MonitorModel>, String>),
    Terminal(Event),
    Clarified(u64, Result<crate::workflow::Intent, String>),
    Planned(u64, Result<crate::workflow::Plan, String>),
    Reviewed(u64, Result<crate::workflow::Plan, String>),
    AutoControl(u64, String, mpsc::UnboundedSender<Control>),
    AutoEvent(u64, String, AgentEvent),
    AutoNodeDone(u64, String, String, Option<String>),
    AutoReport(u64,String),
    AutoDone(u64),
    SkillInstalled(Result<crate::skills::Skill, String>),
    PerfettoExport(Result<std::path::PathBuf, String>),
}

#[derive(Clone, Debug)]
struct MonitorModel {
    name: String,
    availability: f64,
    latency_ms: f64,
}

async fn fetch_monitor() -> Result<Vec<MonitorModel>> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as libc::time_t;
    let format_time = |value: libc::time_t| {
        let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
        let mut output = [0u8; 20];
        // localtime_r and strftime write only into these local buffers.
        unsafe {
            libc::localtime_r(&value, local.as_mut_ptr());
            let local = local.assume_init();
            libc::strftime(output.as_mut_ptr().cast(), output.len(), c"%Y-%m-%d %H:%M:%S".as_ptr(), &local);
        }
        String::from_utf8_lossy(&output[..19]).into_owned()
    };
    let period = [format_time(now - 86_400), format_time(now)];
    let response = reqwest::Client::new()
        .post("http://tool.nanhu.zhejianglab.org/model-monitor/api/probe-metrics/metrics")
        .timeout(Duration::from_secs(8))
        .json(&serde_json::json!({"provider":"maas","period":period}))
        .send().await?
        .error_for_status()?
        .json::<serde_json::Value>().await?;
    if response["success"] != true { bail!("监控接口返回失败"); }
    let metrics = response["data"]["metrics"].as_array().ok_or_else(|| anyhow::anyhow!("监控数据格式不正确"))?;
    Ok(metrics.iter().filter_map(|item| Some(MonitorModel {
        name: item["model"].as_str()?.to_owned(),
        availability: item["availbility"].as_f64()?,
        latency_ms: item["avgLatency"].as_f64()?,
    })).collect())
}

struct PendingApproval {
    token: u64,
    tool: String,
    target: String,
    preview: String,
    scroll: u16,
    max_scroll: u16,
}

#[derive(Default, Clone)]
struct Turn {
    status: Option<crate::task::Status>,
    prompt: String,
    model: String,
    content: String,
    reasoning: String,
    note: String,
    tool_output: String,
    started_at: Option<Instant>,
    duration_ms: Option<u64>,
    markdown_cache: Option<markdown::Cache>,
}

impl From<&Turn> for DisplayTurn {
    fn from(t: &Turn) -> Self { Self { status: t.status, prompt: t.prompt.clone(), model: t.model.clone(), content: t.content.clone(), reasoning: t.reasoning.clone(), note: t.note.clone(), tool_output: t.tool_output.clone(), duration_ms: t.duration_ms } }
}
impl From<DisplayTurn> for Turn {
    fn from(t: DisplayTurn) -> Self { Self { status: t.status, prompt: t.prompt, model: t.model, content: t.content, reasoning: t.reasoning, note: t.note, tool_output: t.tool_output, started_at: None, duration_ms: t.duration_ms, markdown_cache: None } }
}

impl Turn {
    fn finish(&mut self) {
        if let Some(started_at) = self.started_at.take() {
            self.duration_ms = Some(started_at.elapsed().as_millis().min(u64::MAX as u128) as u64);
        }
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
enum PickerKind {
    #[default]
    Models,
    Commands,
    AutopilotModels,
    Sessions,
}

/// 输入 / 弹出的命令列表；纯命令名，带参命令选中后填入前缀继续输入。
const COMMANDS: &[&str] = &[
    "/model",
    "/usage",
    "/clear",
    "/session",
    "/resume",
    "/skills",
    "/skill",
    "/read",
    "/steer",
    "/next",
    "/mouse",
    "/trace",
    "/perf",
    "/plan",
    "/review",
    "/autopilot",
    "/diagnose",
    "/quit",
];

/// Parse path arguments without invoking a shell. Quotes keep spaces in filenames.
fn path_args(text: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else if ch == '\\' && delimiter == '"' {
                current.push(chars.next().ok_or("路径末尾不能是转义符")?);
            } else {
                current.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            started = true;
        } else if ch.is_whitespace() {
            if started {
                args.push(std::mem::take(&mut current));
                started = false;
            }
        } else if ch == '\\' {
            current.push(chars.next().ok_or("路径末尾不能是转义符")?);
            started = true;
        } else {
            current.push(ch);
            started = true;
        }
    }
    if quote.is_some() {
        return Err("路径引号没有闭合".into());
    }
    if started {
        args.push(current);
    }
    if args.iter().any(String::is_empty) {
        return Err("路径不能为空".into());
    }
    Ok(args)
}

struct App {
    config: Config,
    maas_profile: Config,
    mimo_profile: Config,
    deepseek_profile: Config,
    maas_models: Vec<String>,
    monitor_models: Vec<MonitorModel>,
    monitor_error: Option<String>,
    monitor_task: Option<JoinHandle<()>>,
    mouse_capture: bool,
    auto_mode: bool,
    copy_draw_pending: bool,
    selection: Option<(Position, Position)>,
    copy_menu: Option<Rect>,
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
    history: Vec<Message>,
    session: Option<Session>,
    session_choices: Vec<Session>,
    models: Vec<String>,
    picker: Option<ListState>,
    picker_kind: PickerKind,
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
    plan: Option<crate::workflow::Plan>,
    planning_dialogue: Option<PlanningDialogue>,
    plan_model_offer: Option<Vec<String>>,
    auto_model_selection: std::collections::HashSet<String>,
    auto_controls: std::collections::HashMap<String, mpsc::UnboundedSender<Control>>,
    auto_approvals: std::collections::VecDeque<(String, u64, String, String, String)>,
    active_auto_approval: Option<String>,
    workflow_active: bool,
    auto_cancel: Option<tokio::sync::watch::Sender<bool>>,
    planning_active: bool,
    perf_exporting: bool,
}

#[derive(Default)]
struct PlanningDialogue {
    messages: Vec<Message>,
    ready: bool,
    questions: std::collections::VecDeque<crate::workflow::Question>,
    custom_answer: bool,
    total_questions: usize,
    answered_questions: usize,
}

impl PlanningDialogue {
    fn current_question(&self) -> Option<String> {
        self.questions.front().map(|question| {
            let mut text = format!("需求澄清 · 第 {}/{} 题\n{}\n", self.answered_questions + 1, self.total_questions, question.prompt);
            for (index, option) in question.options.iter().enumerate() {
                text.push_str(&format!("{}. {}\n", index + 1, option));
            }
            text.push_str("4. 自定义\n输入 1、2、3 选择，或直接输入自定义回答；输入 4 后可填写任意内容（包括数字）。");
            text
        })
    }

    fn accept_intent(&mut self, intent: crate::workflow::Intent) -> String {
        self.ready = intent.questions.is_empty();
        self.custom_answer = false;
        let additional = self.total_questions > 0 && !intent.questions.is_empty();
        self.total_questions += intent.questions.len();
        self.questions = intent.questions.into();
        let mut text = format!("需求理解：{}\n", intent.summary);
        if let Some(question) = self.current_question() {
            if additional { text.push_str(&format!("根据已补充的信息，还需追加 {} 个问题，总计 {} 题。\n", self.questions.len(), self.total_questions)); }
            text.push_str(&question);
        } else {
            if self.total_questions > 0 { text.push_str(&format!("已回答 {}/{} 题。\n", self.answered_questions, self.total_questions)); }
            text.push_str("请回复「确认」生成 DAG，或继续补充、纠正需求。");
        }
        self.messages.push(Message::Assistant(text.clone()));
        text
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(job) = self.generation.take() {
            job.abort();
        }
        if let Some(job) = self.model_task.take() {
            job.abort();
        }
        if let Some(job) = self.monitor_task.take() { job.abort(); }
    }
}

impl App {
    fn attach_session(&mut self, session: Session) {
        self.planning_dialogue = None;
        self.history = session.history.clone();
        self.turns = session.turns.iter().cloned().map(Turn::from).collect();
        self.status = format!("会话 {} · 已恢复 {} 轮", session.id, self.turns.len());
        self.status.push_str(&session.task.summary());
        self.session = Some(session);
    }

    fn save_session(&mut self) {
        if let Some(session) = &mut self.session {
            session.history.clone_from(&self.history);
            session.turns = self.turns.iter().map(DisplayTurn::from).collect();
            if let Err(error) = session.save() { self.status = format!("保存会话失败：{error:#}"); }
        }
    }

    fn new(config: Config, tx: mpsc::UnboundedSender<Update>) -> Self {
        use clap::{CommandFactory, FromArgMatches};
        let maas_matches = Config::command().get_matches_from(["r-agent", "--provider", "maas"]);
        let mut maas_profile = Config::from_arg_matches(&maas_matches).unwrap();
        maas_profile.initialize(&maas_matches);
        let mimo_matches = Config::command().get_matches_from(["r-agent", "--provider", "mimo"]);
        let mut mimo_profile = Config::from_arg_matches(&mimo_matches).unwrap();
        mimo_profile.initialize(&mimo_matches);
        let deepseek_matches =
            Config::command().get_matches_from(["r-agent", "--provider", "deepseek"]);
        let mut deepseek_profile = Config::from_arg_matches(&deepseek_matches).unwrap();
        deepseek_profile.initialize(&deepseek_matches);
        match config.provider {
            crate::config::Provider::Maas => maas_profile = config.clone(),
            crate::config::Provider::Mimo => mimo_profile = config.clone(),
            crate::config::Provider::DeepSeek => deepseek_profile = config.clone(),
        }
        let maas_models = vec![maas_profile.model.clone()];
        let saved_plan = crate::workflow::Plan::load(&config.workspace).ok().flatten();
        Self {
            maas_profile,
            mimo_profile,
            deepseek_profile,
            maas_models,
            monitor_models: Vec::new(),
            monitor_error: None,
            monitor_task: None,
            config,
            mouse_capture: true,
            auto_mode: false,
            copy_draw_pending: false,
            selection: None,
            copy_menu: None,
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
            session: None,
            session_choices: Vec::new(),
            models: Vec::new(),
            picker: None,
            picker_kind: PickerKind::default(),
            loading_models: false,
            status: "输入消息开始对话，输入 / 查看全部命令".into(),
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
            plan: saved_plan,
            planning_dialogue: None,
            plan_model_offer: None,
            auto_model_selection: std::collections::HashSet::new(),
            auto_controls: std::collections::HashMap::new(),
            auto_approvals: std::collections::VecDeque::new(),
            active_auto_approval: None,
            workflow_active: false,
            auto_cancel: None,
            planning_active: false,
            perf_exporting: false,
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
            format!(" {spinner} {phase} · {} · Shift+Tab 切换 · Enter steer · Esc 停止 ", self.operation_mode())
        } else {
            format!(" 输入 · {} · Shift+Tab 切换 · Enter 发送 · ↑↓ 历史输入 ", self.operation_mode())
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
            Update::PerfettoExport(result) => {
                self.perf_exporting = false;
                self.status = match result {
                    Ok(path) => {
                        let message = format!("Perfetto 文件已导出：{}（可在 ui.perfetto.dev 打开）", path.display());
                        self.turns.push(Turn { prompt: "/perf".into(), model: "R".into(), content: message.clone(), ..Turn::default() });
                        self.save_session();
                        message
                    }
                    Err(error) => format!("Perfetto 导出失败：{error}"),
                };
            }
            Update::SkillInstalled(result) => {
                self.status = match result {
                    Ok(skill) => format!("已安装技能 {}：{}", skill.name, skill.dir.display()),
                    Err(error) => format!("安装技能失败：{error}"),
                };
            }
            Update::Monitor(result) => match result {
                Ok(models) => { self.monitor_models = models; self.monitor_error = None; }
                Err(error) => self.monitor_error = Some(error),
            },
            Update::Models(result) => {
                self.loading_models = false;
                self.model_task = None;
                match result {
                    Ok(models) => {
                        if self.config.provider == crate::config::Provider::Maas {
                            self.maas_models = models.clone();
                            self.models = models;
                        } else {
                            // 拉取条目用当前 provider 标签加前缀；保持在列表前部。
                            let label = self.config.provider.label();
                            self.models = models
                                .into_iter()
                                .map(|m| format!("{label} · {m}"))
                                .collect();
                        }
                        self.merge_provider_models();
                        // 只回填模型弹窗的选中项；命令弹窗的选中不能被打乱的
                        // 启动期 /models 拉取劫持。
                        if self.picker_kind == PickerKind::Models {
                            if let Some(state) = &mut self.picker {
                                state.select(Some(
                                    self.models
                                        .iter()
                                        .position(|m| m == &self.config.model)
                                        .unwrap_or(0),
                                ));
                            }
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
                    AgentEvent::History(history) => { self.history = history; self.save_session(); },
                    AgentEvent::Context(info) => self.context = Some(info),
                    AgentEvent::UsageStarted { step } => self.usage.start(id, step),
                    AgentEvent::Usage {
                        step,
                        usage,
                        finished,
                        complete,
                    } => self.usage.update(id, step, &usage, finished, complete),
                    AgentEvent::DraftProgress(bytes) => {
                        self.status = format!("生成中 · {bytes} 字节 · 等待验收");
                    }
                    AgentEvent::Content(text) => {
                        if let Some(turn) = self.turns.last_mut() {
                            turn.content.push_str(&text);
                        }
                    }
                    AgentEvent::ToolOutput { tool, chunk } => {
                        if let Some(turn) = self.turns.last_mut() { crate::tools::append_output(&mut turn.tool_output, &tool, &chunk); }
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
                            || text.starts_with("模型切换：")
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
                        if self.auto_mode && !requires_manual_approval(&tool, &preview) {
                            if let Some(tx) = &self.controls {
                                let _ = tx.send(Control::Approve { token, allow: true });
                            }
                            self.status = format!("AUTO · 已自动批准 {tool}，等待执行结果");
                            return;
                        }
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
            Update::AutoControl(id, node, control) if id == self.request_id => { self.auto_controls.insert(node, control); }
            Update::AutoEvent(id, node, event) if id == self.request_id => {
                match event {
                    AgentEvent::Approval { token, tool, target, preview } => {
                        if requires_manual_approval(&tool, &preview) {
                            self.auto_approvals.push_back((node, token, tool, target, preview));
                            self.show_next_auto_approval();
                        } else if let Some(control) = self.auto_controls.get(&node) {
                            let _ = control.send(Control::Approve { token, allow: true });
                            self.status = format!("节点 {node}：已自动批准 {tool} {target}");
                        }
                    }
                    AgentEvent::Status(text) => self.status = format!("节点 {node}：{text}"),
                    AgentEvent::ToolOutput { tool, chunk } => {
                        if let Some(turn) = self.turns.last_mut() { crate::tools::append_output(&mut turn.tool_output, &format!("节点 {node} {tool}"), &chunk); }
                    }
                    _ => {}
                }
            }
            Update::AutoReport(id, text) if id==self.request_id => {if let Some(turn)=self.turns.last_mut(){turn.note.push_str(&format!("{text}\n"));}}
            Update::AutoNodeDone(id, node, answer, error) if id == self.request_id => {
                self.auto_controls.remove(&node);
                self.auto_approvals.retain(|(pending, _, _, _, _)| pending != &node);
                if let Some(turn) = self.turns.last_mut() {
                    turn.content.push_str(&format!("\n[{node}] {}\n", if let Some(error) = error { format!("失败：{error}") } else { answer }));
                }
            }
            Update::AutoDone(id) if id == self.request_id => {
                if let Some(turn) = self.turns.last_mut() { turn.finish(); }
                self.workflow_active = false;
                self.auto_cancel = None;
                self.generation = None; self.controls = None; self.auto_controls.clear();
                self.auto_approvals.clear(); self.active_auto_approval = None; self.approval = None;
                self.status = if self.stopping { "Autopilot 已停止；节点进度已保存".into() } else { "Autopilot 已结束；节点结果见上方".into() };
                self.stopping = false;
                if let Some(turn) = self.turns.last() {
                    self.history.push(Message::User(format!("Autopilot 计划：{}", turn.prompt)));
                    self.history.push(Message::Assistant(turn.content.clone()));
                }
                self.save_session();
            }
            Update::Reviewed(id, result) if self.generation.is_some() && id == self.request_id => {
                if let Some(turn) = self.turns.last_mut() { turn.finish(); }
                self.planning_active = false;
                self.generation = None;
                self.controls = None;
                match result {
                    Ok(plan) => {
                        let review_workspace = plan.nodes.iter().find_map(|node| node.review.as_ref().map(|review| review.workspace.as_path())).unwrap_or(&self.config.workspace);
                        if let Err(error) = plan.save(review_workspace) {
                            self.status = format!("保存审查DAG失败：{error}");
                            self.save_session();
                            return;
                        }
                        if let Some(turn) = self.turns.last_mut() {
                            turn.content=format!("{}\n三个独立审查节点并行执行，随后汇总核实。静态模式不运行测试或基准。",plan.display());
                        }
                        self.plan = Some(plan);
                        self.plan_model_offer = None;
                        let model = self.config.model.clone();
                        self.input = format!("/autopilot {model},{model},{model}");
                        self.cursor = self.input.len();
                        self.submit();
                    }
                    Err(error) => {
                        if let Some(turn) = self.turns.last_mut() {
                            turn.note = error.clone();
                        }
                        self.status = format!("无法启动审查：{error}");
                    }
                }
                self.save_session();
            }
            Update::Clarified(id, result) if self.generation.is_some() && id == self.request_id => {
                if let Some(turn) = self.turns.last_mut() { turn.finish(); }
                self.planning_active = false;
                self.generation = None;
                match result {
                    Ok(intent) => {
                        let Some(dialogue) = &mut self.planning_dialogue else { return; };
                        let text = dialogue.accept_intent(intent);
                        if let Some(turn) = self.turns.last_mut() { turn.content = text; }
                        self.status = if dialogue.ready {
                            "需求已整理：回复「确认」生成 DAG，或继续补充".into()
                        } else {
                            format!("等待回答第 {}/{} 题", dialogue.answered_questions + 1, dialogue.total_questions)
                        };
                    }
                    Err(error) => {
                        if let Some(turn) = self.turns.last_mut() { turn.note = error.clone(); }
                        self.status = format!("需求澄清失败：{error}；可补充信息或回复「重试」");
                    }
                }
                self.save_session();
            }
            Update::Planned(id, result) if self.generation.is_some() && id == self.request_id => {
                if let Some(turn) = self.turns.last_mut() { turn.finish(); }
                self.planning_active = false;
                self.generation = None;
                self.controls = None;
                match result {
                    Ok(plan) => {
                        self.planning_dialogue = None;
                        let offer = self.default_maas_models();
                        self.plan_model_offer = (!offer.is_empty()).then_some(offer.clone());
                        self.auto_model_selection = offer.iter().cloned().collect();
                        let save_error = plan.save(&self.config.workspace).err().map(|e| e.to_string());
                        let choices = if self.models.is_empty() { self.config.model.clone() } else { self.models.join(", ") };
                        let default = if offer.is_empty() { "无可用 MaaS 模型".into() } else { offer.join(", ") };
                        let text = format!("{}\n默认模型：{}\nEnter 接受并启动 · Tab 多选模型 · 或接受默认两个 MaaS 模型并开始执行吗？Enter/y 接受 · n/Tab 多选 · 或输入 /autopilot 模型1,模型2\n可选模型：{}", plan.display(), default, choices);
                        self.plan = Some(plan);
                        if let Some(turn) = self.turns.last_mut() { turn.content = text; }
                        self.status = save_error.map_or_else(|| "计划已生成：接受默认 MaaS 模型吗？Enter/y 接受，n/Tab 多选".into(), |e| format!("计划已生成，但保存失败：{e}"));
                    }
                    Err(error) => {
                        if let Some(turn) = self.turns.last_mut() { turn.note = error.clone(); }
                        self.status = format!("计划生成失败：{error}");
                    }
                }
                self.save_session();
            }
            Update::Finished(id, outcome) if self.generation.is_some() && id == self.request_id => {
                if let Some(turn) = self.turns.last_mut() {
                    turn.finish();
                    turn.status = Some(outcome.status);
                }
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
                        turn.note.push_str(&format!("{}：{error}\n", outcome.status.label()));
                    }
                    format!("{}：{error}", outcome.status.label())
                } else if outcome.cancelled {
                    "已停止；实际工具执行记录已保留".into()
                } else {
                    outcome.status.label().into()
                };
                self.save_session();
                if let Some(next) = self.queued.pop_front() {
                    self.start(next);
                }
            }
            _ => {}
        }
    }

    /// 返回 true 表示退出。命令和普通 Prompt 在此分流。
    fn selected_text(&self) -> Option<String> {
        use unicode_width::UnicodeWidthStr;
        let (a, b) = self.selection?;
        let buffer = self.selection_buffer.as_ref()?;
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
        Some(lines.join("\n"))
    }

    fn copy_selection(&mut self) -> Result<()> {
        use std::io::Write;
        let Some(text) = self.selected_text() else { return Ok(()); };
        if text.trim().is_empty() {
            self.status = "选区没有文字，请重新拖选输出内容".into();
            return Ok(());
        }
        if copy_to_system_clipboard(&text) {
            self.status = "已复制到系统剪贴板".into();
            return Ok(());
        }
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
        self.status = "已向终端发送复制请求；当前终端可能禁用 OSC52".into();
        Ok(())
    }

    fn toggle_auto_mode(&mut self) {
        self.auto_mode = !self.auto_mode;
        if self.auto_mode {
            if let Some(approval) = &self.approval {
                if self.active_auto_approval.is_none() && !requires_manual_approval(&approval.tool, &approval.preview) {
                    if let Some(tx) = &self.controls {
                        let _ = tx.send(Control::Approve { token: approval.token, allow: true });
                    }
                    self.approval = None;
                }
            }
        }
        self.status = if self.auto_mode { "AUTO 模式：普通工具自动批准；删除操作仍需确认" } else { "MANUAL 模式：工具逐次确认" }.into();
    }

    fn toggle_mouse(&mut self) {
        self.selection = None;
        self.copy_menu = None;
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
                    "应用鼠标模式：左侧拖选，右键打开复制菜单；/mouse 切换原生鼠标".into()
                } else {
                    "原生鼠标模式：拖选后用终端右键菜单复制；/mouse 切换应用鼠标"
                        .into()
                };
            }
            Err(error) => self.status = format!("切换鼠标模式失败：{error}"),
        }
    }

    fn submit(&mut self) -> bool {
        let trimmed = self.input.trim();
        let input = if trimmed.starts_with('│') { trimmed.trim_start_matches('│').trim_start().to_owned() } else { trimmed.to_owned() };
        if let Some(approval) = &self.approval {
            if input.is_empty() || matches!(input.to_ascii_lowercase().as_str(), "y" | "n") {
                if let Some(node) = self.active_auto_approval.take() {
                    if let Some(tx) = self.auto_controls.get(&node) { let _ = tx.send(Control::Approve { token: approval.token, allow: input.eq_ignore_ascii_case("y") }); }
                }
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
                self.show_next_auto_approval();
                self.reset_input();
                self.status = label;
                return false;
            }
        }
        let claimed_write_approval = self.turns.last().is_some_and(|turn| {
            ["diff", "Diff", "写入", "重写", "保存文件"].iter().any(|word| turn.content.contains(word))
                && ["确认", "批准", "输入 y", "等待"].iter().any(|word| turn.content.contains(word))
        });
        if input.eq_ignore_ascii_case("y") && self.approval.is_none() && claimed_write_approval {
            self.reset_input();
            self.status = if self.auto_mode {
                "没有待审批操作；AUTO 会自动批准普通工具，模型还没有提交有效工具调用".into()
            } else {
                "没有待审批操作；模型还没有提交有效工具调用".into()
            };
            return false;
        }
        if input == "/diagnose" {
            let content = r#"Hang 诊断支持导入训练日志、堆栈，分析候选原因和证据，并在补充材料后续诊。

在终端 Shell 中运行以下命令，把路径和运行编号替换为实际值：

```bash
case_id=$(R diagnose new --job train --run run-001 --symptom '训练停止进展')
R diagnose import "$case_id" /path/to/rank0.log --run run-001 --batch initial --rank 0
R diagnose analyze "$case_id"
R diagnose show "$case_id"
# 调用已配置的模型进行诊断
R diagnose run "$case_id"
R diagnose show "$case_id"
```

本地 analyze 无需模型。run 需要模型服务凭据。用 R diagnose --help 查看所有子命令。"#;
            self.turns.push(Turn { prompt: input.clone(), model: "R".into(), content: content.into(), ..Turn::default() });
            self.save_session();
            self.scroll_back = 0;
            self.reset_input();
            self.status = "已显示 Hang 诊断使用指南".into();
            return false;
        }
        if input == "/session" {
            self.status = self.session.as_ref().map_or_else(|| "没有活动会话".into(), |s| format!("当前会话：{}", s.id));
            self.reset_input();
            return false;
        }
        if input == "/skills" {
            match crate::skills::discover(&self.config.workspace) {
                Ok(skills) => {
                    let content = if skills.is_empty() { "尚未安装技能。用 /skill install 路径 安装。".into() }
                        else { skills.iter().map(|s| format!("{} · {}\n  {}", s.name, s.description, s.dir.display())).collect::<Vec<_>>().join("\n") };
                    self.turns.push(Turn { prompt: input.clone(), model: "R".into(), content, ..Turn::default() });
                    self.save_session();
                    self.scroll_back = 0;
                    self.status = format!("已列出 {} 个技能", skills.len());
                }
                Err(error) => self.status = format!("列出技能失败：{error:#}"),
            }
            self.reset_input();
            return false;
        }
        if input == "/skill" || input == "/skill install" || input == "/skill 安装" {
            self.status = "用法：/skill 名称 任务；/skill install 路径或GitHub地址；也可直接 /skill GitHub地址安装这个技能".into();
            self.reset_input();
            return false;
        }
        if let Some((source, global)) = crate::skills::install_request(&input) {
            if source.is_empty() { self.status = "请提供技能目录或 GitHub URL".into(); }
            else {
                let workspace = self.config.workspace.clone();
                let tx = self.tx.clone();
                tokio::task::spawn_blocking(move || {
                    let result = crate::skills::install(&workspace, &source, global).map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Update::SkillInstalled(result));
                });
                self.status = "正在安装技能…".into();
            }
            self.reset_input();
            return false;
        }
        if input == "/resume" || input.starts_with("/resume ") {
            if self.generation.is_some() || self.approval.is_some() {
                self.status = "请先结束当前任务，再恢复其他会话".into();
            } else if let Some(id) = input.strip_prefix("/resume ").filter(|s| !s.trim().is_empty()) {
                match Session::load(&self.config.workspace, id.trim()) {
                    Ok(session) => self.attach_session(session),
                    Err(error) => self.status = format!("恢复会话失败：{error:#}"),
                }
            } else {
                match Session::list(&self.config.workspace) {
                    Ok(sessions) if sessions.is_empty() => self.status = "当前工作区没有会话".into(),
                    Ok(sessions) => {
                        self.session_choices = sessions;
                        self.picker_kind = PickerKind::Sessions;
                        let mut state = ListState::default(); state.select(Some(0));
                        self.picker = Some(state);
                        self.status = "选择会话：↑↓ 移动，Enter 恢复，Esc 关闭".into();
                    }
                    Err(error) => self.status = format!("列出会话失败：{error:#}"),
                }
            }
            self.reset_input();
            return false;
        }
        if self.plan_model_offer.is_some() && self.generation.is_none() && self.approval.is_none() {
            if input.eq_ignore_ascii_case("y") {
                self.reset_input();
                return self.submit();
            }
            if input.eq_ignore_ascii_case("n") {
                self.reset_input();
                self.open_autopilot_picker();
                return false;
            }
        }
        if input.is_empty() {
            if self.generation.is_none() && self.approval.is_none() {
                if let Some(models) = self.plan_model_offer.take() {
                    self.input = format!("/autopilot {}", models.join(","));
                    self.cursor = self.input.len();
                    return self.submit();
                }
            }
            return false;
        }
        if input == "/quit" || input == "/exit" {
            return true;
        }
        if input == "/review" || input.starts_with("/review ") {
            if self.generation.is_some() {
                self.status = "请等待当前任务结束，或先停止再启动审查".into();
                return false;
            }
            let args = match path_args(input.strip_prefix("/review").unwrap().trim()) {
                Ok(args) if args.len() <= 1 => args,
                _ => {
                    self.status = "用法：/review [路径]；支持绝对路径，带空格路径使用引号".into();
                    return false;
                }
            };
            let target = args.first().cloned().unwrap_or_else(|| ".".into());
            self.remember_input(&input);
            self.reset_input();
            self.picker = None;
            self.run_at = Instant::now();
            self.turns.push(Turn {
                prompt: input.clone(),
                model: "review DAG".into(),
                started_at: Some(self.run_at),
                ..Turn::default()
            });
            self.request_id += 1;
            let id = self.request_id;
            let tx = self.tx.clone();
            let config = self.config.clone();
            self.plan = None;
            self.planning_dialogue = None;
            self.plan_model_offer = None;
            self.planning_active = true;
            self.status = "正在冻结审查范围并建立四节点DAG".into();
            self.generation = Some(tokio::spawn(async move {
                let result =
                    tokio::task::spawn_blocking(move || crate::review::create(&config, &target))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r.map_err(|e| format!("{e:#}")));
                let _ = tx.send(Update::Reviewed(id, result));
            }));
            return false;
        }
        if input == "/plan" { self.status = "用法：/plan 任务描述".into(); return false; }
        if input == "/autopilot" { self.status = "用法：/autopilot 模型1,模型2；停止后用 /autopilot resume 模型1,模型2".into(); return false; }
        if let Some(models) = input.strip_prefix("/autopilot ") {
            let (resume, models) = if let Some(rest) = models.strip_prefix("resume ") { (true, rest) } else { (false, models) };
            if self.generation.is_some() { self.status = "请等待当前任务结束".into(); return false; }
            let Some(mut plan) = self.plan.clone() else { self.status = "请先用 /plan 任务描述 生成计划".into(); return false; };
            if let Err(error) = plan.apply_policy(&self.config.required_node_checks).and_then(|_| plan.validate_executable()) { self.status = format!("{error:#}"); return false; }
            let selections: Vec<_> = models.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            if selections.is_empty() { self.status = "请选择至少一个模型".into(); return false; }
            let mut configs = Vec::new();
            for selection in selections {
                let Some(config) = self.config_for_model(selection) else { self.status = format!("模型 {selection} 不在可选列表；用 /model 查看"); return false; };
                configs.push(config);
            }
            let workflow_root = plan.nodes.iter()
                .find_map(|node| node.review.as_ref().map(|review| review.workspace.as_path()))
                .unwrap_or(&self.config.workspace);
            let previous = match crate::workflow::Progress::load(workflow_root) {
                Ok(value) => value,
                Err(error) => { self.status = format!("读取 Autopilot 进度失败：{error}"); return false; }
            };
            let same = previous.as_ref().is_some_and(|p| serde_json::to_value(&p.plan).ok() == serde_json::to_value(&plan).ok());
            if resume {
                if !same { self.status = "没有可恢复的同一计划".into(); return false; }
                if previous.as_ref().is_some_and(|p| p.schema_version != crate::node_state::PROGRESS_SCHEMA) { self.status = "旧版进度缺少结构化状态或独立验收记录，不能安全恢复；请核实后重新 /plan".into(); return false; }
                if previous.as_ref().is_some_and(|p| p.nodes.values().any(|n| n.state == "running" || n.state == "needs_review")) {
                    self.status = "存在运行中或副作用结果待核实的节点；先对账，再规划剩余工作".into(); return false;
                }
            } else if same && previous.as_ref().is_some_and(|p| !p.nodes.is_empty()) {
                self.status = "该计划已有执行记录；用 /autopilot resume 模型1,模型2 恢复安全节点".into(); return false;
            }
            let previous = if resume { previous } else { None };
            self.plan_model_offer = None;
            self.remember_input(&input); self.reset_input();
            self.run_at = Instant::now();
            self.turns.push(Turn { prompt: format!("Autopilot：{}", plan.goal), model: configs.iter().map(|c| c.model.as_str()).collect::<Vec<_>>().join(", "), started_at: Some(self.run_at), ..Turn::default() });
            self.request_id += 1; let id = self.request_id; let tx = self.tx.clone();
            self.status = "Autopilot 正在按 DAG 执行".into();
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
            self.auto_cancel = Some(cancel_tx);
            self.workflow_active = true;
            self.generation = Some(tokio::spawn(async move { run_autopilot(plan, configs, tx, id, cancel_rx, previous).await; }));
            return false;
        }
        if let Some(task) = input.strip_prefix("/plan ") {
            if self.generation.is_some() { self.status = "请等待当前任务结束".into(); return false; }
            if task.trim().is_empty() { self.status = "用法：/plan 任务描述".into(); return false; }
            self.plan = None;
            self.plan_model_offer = None;
            self.planning_dialogue = Some(PlanningDialogue::default());
            self.continue_planning(input.clone(), task.to_owned());
            return false;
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
            self.picker_kind = PickerKind::Models;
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
            if self.config.trace_file.is_none() {
                self.config.trace_file = Some(self.config.workspace.join("r-agent-trace.jsonl"));
                self.config.trace_content = true;
                self.status = "完整 Trace 已开启：工作区 r-agent-trace.jsonl（0600，下次任务起记录；本次启动的后续任务继续追加）".into();
            } else {
                self.config.trace_file = None;
                self.status = "Trace 已关闭；已写入的内容保留".into();
            }
            self.reset_input();
            return false;
        }
        if input == "/perf" || input.starts_with("/perf ") {
            if self.perf_exporting {
                self.status = "上一次 Perfetto 导出仍在进行".into();
                self.reset_input();
                return false;
            }
            let args = match path_args(input.strip_prefix("/perf").unwrap_or_default()) {
                Ok(args) if args.is_empty() || args.len() == 2 => args,
                Ok(_) => {
                    self.status = "用法：/perf 或 /perf 原文件 目标文件；路径含空格时加引号".into();
                    self.reset_input();
                    return false;
                }
                Err(error) => {
                    self.status = error;
                    self.reset_input();
                    return false;
                }
            };
            let workspace = self.config.workspace.clone();
            let (source, target) = match args.as_slice() {
                [] => (
                    self.config.trace_file.clone().unwrap_or_else(|| workspace.join("r-agent-trace.jsonl")),
                    workspace.join("r-agent-perfetto.json"),
                ),
                [input, output] => (workspace.join(input), workspace.join(output)),
                _ => unreachable!(),
            };
            let tx = self.tx.clone();
            tokio::task::spawn_blocking(move || {
                let result = crate::trace::export_perfetto(&source, &target)
                    .map(|()| target)
                    .map_err(|error| format!("{error:#}"));
                let _ = tx.send(Update::PerfettoExport(result));
            });
            self.perf_exporting = true;
            self.status = "正在导出 Perfetto 文件…".into();
            self.reset_input();
            return false;
        }
        if input == "/mouse" {
            self.toggle_mouse();
            self.reset_input();
            return false;
        }
        if self.generation.is_some() {
            if self.planning_active {
                self.status = "正在分析需求或生成计划；输入已保留，请等待或 Esc 停止".into();
                return false;
            }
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
            } else if self.workflow_active {
                let text = input.strip_prefix("/steer ").unwrap_or(&input).to_owned();
                let saved = self.plan.as_ref().ok_or_else(|| anyhow::anyhow!("缺少工作流计划"))
                    .and_then(|plan| crate::workflow::amend(&self.config.workspace, plan, text.clone()));
                if let Err(error) = saved { self.status = format!("保存补充要求失败：{error:#}"); return false; }
                let sent = self.auto_controls.values().filter(|tx| tx.send(Control::Steer(text.clone())).is_ok()).count();
                if sent == 0 {
                    self.status = "补充要求已保存，后续节点会收到；已完成节点未重新审查".into();
                    return false;
                }
                self.auto_approvals.clear();
                self.active_auto_approval = None;
                self.status = format!("steer 已发送给 {sent} 个运行中的节点；后续节点也会收到；已完成节点未重新审查");
            }
            self.remember_input(&input);
            self.reset_input();
            return false;
        }
        if input == "/clear" {
            self.reset_input();
            if self.session.is_some() {
                match Session::new(&self.config.workspace) {
                    Ok(session) => self.session = Some(session),
                    Err(error) => { self.status = format!("创建新会话失败：{error:#}"); return false; }
                }
            }
            self.turns.clear();
            self.history.clear();
            self.plan = None;
            self.planning_dialogue = None;
            self.plan_model_offer = None;
            self.auto_model_selection.clear();
            let _ = std::fs::remove_file(self.config.workspace.join(".r-agent/plan.json"));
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
            if let Some((name, _)) = crate::skills::invocation(&input) {
                if crate::skills::find(&self.config.workspace, name).is_ok() {
                    self.planning_dialogue = None;
                    self.plan_model_offer = None;
                    self.remember_input(&input);
                    self.reset_input();
                    self.start(input);
                    return false;
                }
            }
            self.status = "未知命令，输入 / 查看命令列表".into();
            return false;
        }
        if input.starts_with("/skill ") || input.starts_with('$') {
            if let Some((name, _)) = crate::skills::invocation(&input) {
                if let Err(error) = crate::skills::find(&self.config.workspace, name) {
                    self.status = format!("{error:#}");
                    return false;
                }
            }
        }
        if self.planning_dialogue.is_some()
            && !input.starts_with("/read ") && !input.starts_with("/skill ") && !input.starts_with('$')
        {
            let answer = input.strip_prefix("/steer ").unwrap_or(&input).to_owned();
            self.continue_planning(input, answer);
            return false;
        }
        self.planning_dialogue = None;
        self.plan_model_offer = None;
        self.remember_input(&input);
        self.reset_input();
        self.start(input);
        false
    }

    fn continue_planning(&mut self, input: String, mut answer: String) {
        let Some(dialogue) = &mut self.planning_dialogue else { return; };
        if let Some(question) = dialogue.questions.front() {
            if !dialogue.custom_answer {
                match answer.trim() {
                    "1" | "2" | "3" => {
                        let index = answer.trim().parse::<usize>().expect("validated option") - 1;
                        answer = question.options[index].clone();
                    }
                    "4" => {
                        dialogue.custom_answer = true;
                        self.status = "自定义回答：请输入内容后按 Enter（数字也会作为原文提交）".into();
                        self.remember_input(&input);
                        self.reset_input();
                        return;
                    }
                    text if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) => {
                        self.status = "无效选项：请输入 1、2、3，或输入 4 自定义；也可直接输入文字".into();
                        return;
                    }
                    _ => {}
                }
            }
            dialogue.custom_answer = false;
        }
        let generate = dialogue.ready && matches!(answer.trim().to_lowercase().as_str(), "确认" | "确认生成" | "y" | "yes");
        dialogue.messages.push(Message::User(answer));
        if dialogue.questions.pop_front().is_some() { dialogue.answered_questions += 1; }
        let next_question = dialogue.current_question();
        if let Some(text) = &next_question { dialogue.messages.push(Message::Assistant(text.clone())); }
        let conversation = dialogue.messages.clone();
        if !generate { dialogue.ready = false; }
        self.remember_input(&input);
        self.reset_input();
        self.run_at = Instant::now();
        self.scroll_back = 0;
        self.turns.push(Turn { prompt: input, model: self.config.model.clone(), started_at: Some(self.run_at), ..Turn::default() });
        if let Some(text) = next_question {
            if let Some(turn) = self.turns.last_mut() {
                turn.content = text;
                turn.finish();
            }
            let dialogue = self.planning_dialogue.as_ref().expect("active planning dialogue");
            self.status = format!("等待回答第 {}/{} 题", dialogue.answered_questions + 1, dialogue.total_questions);
            self.save_session();
            return;
        }
        self.request_id += 1;
        let id = self.request_id;
        let tx = self.tx.clone();
        let config = self.config.clone();
        self.status = if generate { "正在根据已确认需求生成 DAG 计划".into() } else { "正在识别意图并整理需求问题".into() };
        self.planning_active = true;
        self.generation = Some(tokio::spawn(async move {
            let update = if generate {
                Update::Planned(id, crate::workflow::create(&config, &conversation).await.map_err(|e| format!("{e:#}")))
            } else {
                Update::Clarified(id, crate::workflow::clarify(&config, &conversation).await.map_err(|e| format!("{e:#}")))
            };
            let _ = tx.send(update);
        }));
    }

    fn default_maas_models(&self) -> Vec<String> {
        let prefix = if self.config.provider == crate::config::Provider::Maas { "" } else { "MaaS · " };
        let mut available: Vec<String> = self.maas_models.iter().map(|m| format!("{prefix}{m}")).filter(|m| self.models.contains(m) || m == &self.config.model).collect();
        available.dedup();
        let mut chosen = Vec::new();
        for preferred in ["DeepSeek-V4.1-Flash", "DeepSeek-V4-Flash"] {
            let label = format!("{prefix}{preferred}");
            if available.contains(&label) && !chosen.contains(&label) { chosen.push(label); }
        }
        for model in available.drain(..) {
            if chosen.len() >= 2 { break; }
            if !chosen.contains(&model) { chosen.push(model); }
        }
        chosen
    }

    fn open_autopilot_picker(&mut self) {
        if self.plan.is_none() || self.generation.is_some() || self.approval.is_some() { return; }
        let mut state = ListState::default();
        let first = self.models.iter().position(|model| self.auto_model_selection.contains(model)).unwrap_or(0);
        state.select(Some(first));
        self.picker_kind = PickerKind::AutopilotModels;
        self.picker = Some(state);
        self.status = "选择 Autopilot 模型：↑↓ 移动，Space 勾选，Enter 启动，Esc 返回".into();
    }

    fn toggle_autopilot_model(&mut self) {
        if let Some(model) = self.picker.as_ref().and_then(ListState::selected).and_then(|i| self.models.get(i)).cloned() {
            if !self.auto_model_selection.insert(model.clone()) { self.auto_model_selection.remove(&model); }
        }
    }

    fn start_selected_autopilot(&mut self) {
        let selected: Vec<_> = self.models.iter().filter(|m| self.auto_model_selection.contains(*m)).cloned().collect();
        if selected.is_empty() { self.status = "至少选择一个模型".into(); return; }
        self.picker = None;
        self.input = format!("/autopilot {}", selected.join(","));
        self.cursor = self.input.len();
        self.submit();
    }

    fn config_for_model(&self, selection: &str) -> Option<Config> {
        let (provider, model) = if let Some(m) = selection.strip_prefix("MiMo · ") { (crate::config::Provider::Mimo, m) }
            else if let Some(m) = selection.strip_prefix("DeepSeek · ") { (crate::config::Provider::DeepSeek, m) }
            else if let Some(m) = selection.strip_prefix("MaaS · ") { (crate::config::Provider::Maas, m) }
            else { (self.config.provider, selection) };
        if !self.models.iter().any(|m| m == selection || m.ends_with(&format!(" · {selection}"))) && selection != self.config.model { return None; }
        let mut config = match provider { crate::config::Provider::Maas => self.maas_profile.clone(), crate::config::Provider::Mimo => self.mimo_profile.clone(), crate::config::Provider::DeepSeek => self.deepseek_profile.clone() };
        config.model = model.to_owned(); config.fallback_models.clear(); config.discover_fallbacks = false;
        config.workspace = self.config.workspace.clone();
        config.required_node_checks = self.config.required_node_checks.clone();
        config.node_checks.clone_from(&self.config.node_checks);
        config.acceptance_file = self.config.acceptance_file.clone();
        config.mcp_config = self.config.mcp_config.clone();
        config.trace_file = self.config.trace_file.clone();
        config.trace_content = self.config.trace_content;
        if provider != crate::config::Provider::Maas && config.api_key.is_none() { return None; }
        Some(config)
    }

    fn show_next_auto_approval(&mut self) {
        if self.approval.is_some() { return; }
        if let Some((node, token, tool, target, preview)) = self.auto_approvals.pop_front() {
            self.active_auto_approval = Some(node.clone());
            self.approval = Some(PendingApproval { token, tool, target, preview, scroll: 0, max_scroll: 0 });
            self.status = format!("节点 {node} 待审批 [y/N]");
        }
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
            status: Some(crate::task::Status::Running),
            prompt: input.clone(),
            model: self.config.model.clone(),
            started_at: Some(self.run_at),
            ..Turn::default()
        });
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        self.controls = Some(control_tx);
        let mut config = self.config.clone();
        config.auto_approve_tools = self.auto_mode;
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
        if self.generation.is_none() {
            if self.planning_dialogue.take().is_some() { self.status = "已退出需求澄清".into(); }
            return;
        }
        if self.workflow_active {
            if let Some(cancel) = &self.auto_cancel { let _ = cancel.send(true); }
            for tx in self.auto_controls.values() { let _ = tx.send(Control::Cancel); }
            self.stopping = true;
            self.approval = None;
            self.auto_approvals.clear();
            self.active_auto_approval = None;
            self.status = "正在停止 Autopilot；等待节点保存结果".into();
            return;
        }
        if self.planning_active {
            if let Some(job) = self.generation.take() { job.abort(); }
            self.planning_active = false;
            self.planning_dialogue = None;
            if let Some(turn) = self.turns.last_mut() { turn.finish(); }
            self.save_session();
            self.status = "已停止生成计划".into();
            return;
        }
        if let Some(tx) = &self.controls { let _ = tx.send(Control::Cancel); }
        self.stopping = true;
        self.approval = None;
        self.queued.clear();
        self.status = "正在停止；等待执行记录保存，不会回滚已经发生的变更".into();
    }

    fn merge_provider_models(&mut self) {
        // 注入条目一律追加在拉取条目之后（tui_smoke 依赖列表前部的顺序不变量）。
        for (label, id) in [
            ("MiMo", self.mimo_profile.model.clone()),
            ("MiMo", "mimo-v2.6-pro".to_owned()),
            ("MiMo", "mimo-v2.6-flash".to_owned()),
            ("DeepSeek", self.deepseek_profile.model.clone()),
            ("DeepSeek", "deepseek-chat".to_owned()),
            ("DeepSeek", "deepseek-reasoner".to_owned()),
        ] {
            let entry = format!("{label} · {id}");
            if !self.models.contains(&entry) {
                self.models.push(entry);
            }
        }
        if self.config.provider != crate::config::Provider::Maas {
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
                } else if let Some(id) = selected.strip_prefix("DeepSeek · ") {
                    (crate::config::Provider::DeepSeek, id.to_owned())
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
                    if provider == crate::config::Provider::DeepSeek
                        && self.deepseek_profile.api_key.is_none()
                    {
                        self.status = "请先设置 DEEPSEEK_API_KEY 并重启，再选择 DeepSeek 模型".into();
                        return;
                    }
                    match self.config.provider {
                        crate::config::Provider::Maas => self.maas_profile = self.config.clone(),
                        crate::config::Provider::Mimo => self.mimo_profile = self.config.clone(),
                        crate::config::Provider::DeepSeek => {
                            self.deepseek_profile = self.config.clone();
                        }
                    }
                    let profile = match provider {
                        crate::config::Provider::Maas => &self.maas_profile,
                        crate::config::Provider::Mimo => &self.mimo_profile,
                        crate::config::Provider::DeepSeek => &self.deepseek_profile,
                    };
                    self.config.provider = provider;
                    self.config.base_url = profile.base_url.clone();
                    self.config.api_key = profile.api_key.clone();
                    self.config.fallback_models = profile.fallback_models.clone();
                    self.config.discover_fallbacks = profile.discover_fallbacks;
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

    fn command_matches(&self) -> Vec<&'static str> {
        if !self.input.starts_with('/') || self.input.chars().any(char::is_whitespace) { return Vec::new(); }
        COMMANDS.iter().copied().filter(|command| command.starts_with(&self.input)).collect()
    }

    fn refresh_command_picker(&mut self) {
        if self.picker.is_some() && self.picker_kind != PickerKind::Commands { return; }
        if self.approval.is_some() || self.generation.is_some() || self.command_matches().is_empty() {
            if self.picker_kind == PickerKind::Commands { self.picker = None; }
            return;
        }
        let mut state=ListState::default(); state.select(Some(0));
        self.picker_kind=PickerKind::Commands; self.picker=Some(state);
    }

    fn complete_command(&mut self) {
        let command=self.picker.as_ref().and_then(ListState::selected).and_then(|i|self.command_matches().get(i).copied());
        if let Some(command)=command {
            self.reset_input();self.insert_input(command);
            if matches!(command,"/read"|"/steer"|"/next"|"/plan"|"/review"|"/autopilot"|"/skill") {self.insert_input(" ");}
        }
        self.picker=None;
    }

    fn operation_mode(&self) -> &str {
        if self.workflow_active
            && self
                .plan
                .as_ref()
                .is_some_and(|p| p.nodes.iter().any(|n| n.review.is_some()))
        {
            "REVIEW DAG"
        } else if self.planning_dialogue.is_some() {
            "PLAN"
        } else if self.auto_mode {
            "AUTO"
        } else {
            "MANUAL"
        }
    }

    fn picker_len(&self) -> usize {
        match self.picker_kind {
            PickerKind::Models => self.models.len(),
            PickerKind::Commands => self.command_matches().len(),
            PickerKind::AutopilotModels => self.models.len(),
            PickerKind::Sessions => self.session_choices.len(),
        }
    }

    fn select_session(&mut self) {
        let selected = self.picker.as_ref().and_then(ListState::selected)
            .and_then(|i| self.session_choices.get(i)).cloned();
        self.picker = None;
        if let Some(session) = selected { self.attach_session(session); }
    }

    /// 命令弹窗 Enter：带参命令把前缀填入输入框继续输入，
    /// 其余命令直接走 submit() 的全部分发与守卫；返回是否退出。
    fn select_command(&mut self) -> bool {
        let Some(index) = self.picker.as_ref().and_then(ListState::selected) else {
            self.picker = None;
            return false;
        };
        let Some(command) = self.command_matches().get(index).copied() else {
            self.picker = None;
            return false;
        };
        match command {
            "/read" | "/steer" | "/next" | "/plan" | "/review" | "/autopilot" | "/skill" => {
                self.picker = None;
                self.reset_input();
                self.insert_input(&format!("{command} "));
                false
            }
            _ => {
                self.picker = None;
                self.input = command.to_owned();
                self.cursor = self.input.len();
                self.submit()
            }
        }
    }

}

fn terminal_text(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn copy_to_system_clipboard(text: &str) -> bool {
    use std::{io::Write, process::{Command, Stdio}};
    let mut commands: Vec<(&str, &[&str])> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        commands.push(("wl-copy", &["--type", "text/plain;charset=utf-8"]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        commands.push(("xclip", &["-selection", "clipboard", "-in"]));
        commands.push(("xsel", &["--clipboard", "--input"]));
    }
    for (program, args) in commands {
        let Ok(mut child) = Command::new(program).args(args).stdin(Stdio::piped())
            .stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { continue; };
        let wrote = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        if !wrote { let _ = child.kill(); let _ = child.wait(); continue; }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return true,
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                Ok(None) => { let _ = child.kill(); let _ = child.wait(); break; }
            }
        }
    }
    false
}

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        ratatui::restore();
    }
}

pub async fn run(config: Config, session: Session) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("TUI 需要交互终端；单次调用请使用 r-agent 'Prompt'");
    }
    let mut terminal = ratatui::try_init()?;
    let _restore = Restore;
    execute!(io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new(config, tx);
    app.attach_session(session);
    app.load_models();
    let monitor_tx = app.tx.clone();
    app.monitor_task = Some(tokio::spawn(async move {
        loop {
            let result = fetch_monitor().await.map_err(|error| format!("{error:#}"));
            if monitor_tx.send(Update::Monitor(result)).is_err() { break; }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }));
    event_loop(&mut terminal, &mut app, &mut rx).await
}

async fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<Update>,
) -> Result<()> {
    // 终端输入由独立线程转发；主循环只在有事件或 spinner 换帧时唤醒，
    // 空闲时不空转（旧实现每 16ms 轮询一次）。
    let input_tx = app.tx.clone();
    std::thread::Builder::new()
        .name("tui-input".into())
        .spawn(move || {
            while let Ok(event) = event::read() {
                if input_tx.send(Update::Terminal(event)).is_err() {
                    break;
                }
            }
        })
        .expect("启动终端输入线程失败");
    loop {
        let first = if app.generation.is_some() {
            // 生成中按 spinner 帧率（100ms/帧）定时唤醒换帧；超时仅用于换帧。
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .unwrap_or_default()
        } else {
            rx.recv().await
        };
        let mut pending = first;
        while let Some(update) = pending.take() {
            pending = rx.try_recv().ok();
            match update {
                Update::Terminal(event) => {
                    if terminal_event(app, event)? {
                        return Ok(());
                    }
                }
                update => app.update(update),
            }
        }
        terminal.draw(|f| app.draw(f))?;
        app.copy_draw_pending = false;
    }
}

/// 处理一个终端输入事件；返回 true 表示请求退出。
fn terminal_event(app: &mut App, event: Event) -> Result<bool> {
    match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if app.copy_menu.is_some() {
                        match key.code {
                            KeyCode::Enter | KeyCode::Char('c') => {
                                app.copy_selection()?;
                                app.copy_menu = None;
                                app.selection = None;
                                app.selection_buffer = None;
                                return Ok(false);
                            }
                            KeyCode::Esc => {
                                app.copy_menu = None;
                                return Ok(false);
                            }
                            _ => {}
                        }
                    }
                    if app.selection.is_some()
                        && key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        app.copy_selection()?;
                        return Ok(false);
                    }
                    app.selection = None;
                    app.selection_buffer = None;
                    app.copy_menu = None;
                    if key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT)) {
                        app.toggle_auto_mode();
                        return Ok(false);
                    }
                    let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c');
                    if !ctrl_c {
                        app.exit_armed_at = None;
                    }
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        match key.code {
                            KeyCode::Char('c') if key.kind == KeyEventKind::Press => {
                                if app.request_exit(Instant::now()) {
                                    return Ok(true);
                                }
                            }
                            KeyCode::Char('d') => return Ok(true),
                            KeyCode::Char('r') => {
                                app.config.show_reasoning = !app.config.show_reasoning
                            }
                            KeyCode::Char('u') => {
                                app.picker = None;
                                app.reset_input();
                            }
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
                            KeyCode::Backspace if app.picker_kind == PickerKind::Commands => {
                                app.backspace();
                                app.refresh_command_picker();
                            }
                            KeyCode::Up | KeyCode::Down if app.picker_len() > 0 => {
                                let len = app.picker_len();
                                let state = app.picker.as_mut().unwrap();
                                let current = state.selected().unwrap_or(0);
                                state.select(Some(if key.code == KeyCode::Down {
                                    (current + 1) % len
                                } else {
                                    (current + len - 1) % len
                                }));
                            }
                            KeyCode::Tab if app.picker_kind == PickerKind::Commands => app.complete_command(),
                            KeyCode::Left if app.picker_kind == PickerKind::Commands => app.move_left(),
                            KeyCode::Right if app.picker_kind == PickerKind::Commands => app.move_right(),
                            KeyCode::Enter if app.picker_kind == PickerKind::Commands => {
                                if app.select_command() {
                                    return Ok(true);
                                }
                            }
                            KeyCode::Enter if app.picker_kind == PickerKind::AutopilotModels => app.start_selected_autopilot(),
                            KeyCode::Char(' ') if app.picker_kind == PickerKind::AutopilotModels => app.toggle_autopilot_model(),
                            KeyCode::Enter if app.picker_kind == PickerKind::Sessions => app.select_session(),
                            KeyCode::Enter => app.select_model(),
                            KeyCode::Char(ch) if app.picker_kind == PickerKind::Commands => {
                                app.insert_input(&ch.to_string());
                                app.refresh_command_picker();
                            }
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Esc if app.stats_open => app.stats_open = false,
                            KeyCode::Esc => app.cancel(),
                            KeyCode::Tab if app.plan_model_offer.is_some() && app.input.is_empty() => app.open_autopilot_picker(),
                            KeyCode::Enter => {
                                if app.submit() {
                                    return Ok(true);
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
                            KeyCode::Backspace => {app.backspace();app.refresh_command_picker();},
                            KeyCode::Char('/')
                                if app.input.is_empty() && app.approval.is_none() && app.generation.is_none() =>
                            {
                                // 空输入框键入 / 打开命令列表；Esc 后留 "/" 仍可手打。
                                app.insert_input("/");
                                let mut state = ListState::default();
                                state.select(Some(0));
                                app.picker = Some(state);
                                app.picker_kind = PickerKind::Commands;
                            }
                            KeyCode::Char(ch) => {app.insert_input(&ch.to_string());app.refresh_command_picker();},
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
                        && (app.chat_area.contains(Position::new(mouse.column, mouse.row))
                            || (app.selection.is_some() && matches!(mouse.kind, MouseEventKind::Down(event::MouseButton::Right)))
                            || (app.copy_menu.is_some() && matches!(mouse.kind, MouseEventKind::Down(event::MouseButton::Left)))
                            || (app.selection.is_some() && matches!(mouse.kind, MouseEventKind::Drag(event::MouseButton::Left) | MouseEventKind::Up(event::MouseButton::Left)))
                            || (matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
                                && mouse.row >= app.chat_area.y
                                && mouse.row < app.chat_area.bottom())) =>
                {
                    match mouse.kind {
                        MouseEventKind::Down(event::MouseButton::Left) => {
                            if let Some(menu) = app.copy_menu.take() {
                                if menu.contains(Position::new(mouse.column, mouse.row)) {
                                    app.copy_selection()?;
                                    app.selection = None;
                                    app.selection_buffer = None;
                                    return Ok(false);
                                }
                            }
                            if !app.chat_area.contains(Position::new(mouse.column, mouse.row)) {
                                app.selection = None;
                                app.selection_buffer = None;
                                return Ok(false);
                            }
                            let point = Position::new(mouse.column, mouse.row);
                            app.selection = Some((point, point));
                            app.selection_buffer = app.screen_buffer.clone();
                        }
                        MouseEventKind::Down(event::MouseButton::Right) if app.selection.is_some() => {
                            let width = app.chat_area.width.min(22);
                            let height = app.chat_area.height.min(3);
                            app.copy_menu = Some(Rect::new(
                                mouse.column.min(app.chat_area.right().saturating_sub(width)).max(app.chat_area.x),
                                mouse.row.min(app.chat_area.bottom().saturating_sub(height)).max(app.chat_area.y),
                                width,
                                height,
                            ));
                        }
                        MouseEventKind::Drag(event::MouseButton::Left) => {
                            if let Some((_, end)) = &mut app.selection {
                                *end = Position::new(
                                    mouse.column.clamp(app.chat_area.x.saturating_add(1), app.chat_area.right().saturating_sub(2).max(app.chat_area.x.saturating_add(1))),
                                    mouse.row.clamp(app.chat_area.y.saturating_add(1), app.chat_area.bottom().saturating_sub(2).max(app.chat_area.y.saturating_add(1))),
                                );
                            }
                        }
                        MouseEventKind::Up(event::MouseButton::Left) => {
                            if let Some((_, end)) = &mut app.selection {
                                *end = Position::new(
                                    mouse.column.clamp(app.chat_area.x.saturating_add(1), app.chat_area.right().saturating_sub(2).max(app.chat_area.x.saturating_add(1))),
                                    mouse.row.clamp(app.chat_area.y.saturating_add(1), app.chat_area.bottom().saturating_sub(2).max(app.chat_area.y.saturating_add(1))),
                                );
                            }
                            app.status = "已选中左侧内容；右键打开复制菜单".into();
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
                Event::Paste(text) if app.picker.is_none() || app.picker_kind == PickerKind::Commands => {
                    app.exit_armed_at = None;
                    app.insert_input(&text.replace(['\r', '\n'], " "));
                    app.refresh_command_picker();
                }
                _ => {}
    }
    Ok(false)
}

async fn run_autopilot(plan: crate::workflow::Plan, configs: Vec<Config>, tx: mpsc::UnboundedSender<Update>, run_id: u64, cancelled: tokio::sync::watch::Receiver<bool>, previous: Option<crate::workflow::Progress>) {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let bridge = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            let update = match event {
                crate::engine::Event::Report(id,text) => Update::AutoReport(id,text),
                crate::engine::Event::NodeDone(id,node,answer,error) => Update::AutoNodeDone(id,node,answer,error),
                crate::engine::Event::Done(id) => Update::AutoDone(id),
                crate::engine::Event::Agent(id,node,event) => Update::AutoEvent(id,node,event),
                crate::engine::Event::Control(id,node,control) => Update::AutoControl(id,node,control),
            };
            if tx.send(update).is_err() { break; }
        }
    });
    crate::engine::run(plan, configs, event_tx, run_id, cancelled, previous).await;
    let _ = bridge.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::ToolOutcome;
    use clap::Parser;
    use ratatui::{backend::TestBackend, Terminal};
    use serde_json::json;

    fn app() -> App {
        let config = Config::parse_from(["r-agent"]);
        let (tx, _) = mpsc::unbounded_channel();
        App::new(config, tx)
    }

    #[tokio::test]
    async fn plan_clarifies_multiple_rounds_before_creating_dag() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let responses = vec![
                json!({"summary":"", "questions":[]}),
                json!("无效初始回答"),
                json!(""),
                json!({"summary":"用户希望改进项目，范围未定", "questions":[{"prompt":"希望交付什么？","options":["交付代码","交付接口文档","交付测试"]},{"prompt":"成功标准是什么？","options":["只读检查，不修改文件","补齐文档","运行验证"]}]}),
                json!({"summary":"交付接口文档，验收尚未确定", "questions":[{"prompt":"文档需要覆盖哪些接口？","options":["全部公共接口","仅新增接口","仅变更接口"]}]}),
                json!("无效末轮回答：下面直接讲解原始问题"),
                json!({"summary":"只读检查 SPEC.md 中全部公共接口的文档完整性", "questions":[]}),
                json!({"goal":"检查全部公共接口文档", "nodes":[{"id":"inspect", "task":"读取 SPEC.md 检查公共接口文档完整性", "kind":"observe", "depends_on":[], "acceptance":[{"type":"read", "path":"SPEC.md"}]}]}),
            ];
            let mut requests = Vec::new();
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                let end = loop {
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") { break end + 4; }
                };
                let length: usize = String::from_utf8_lossy(&bytes[..end]).lines()
                    .find_map(|line| line.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap();
                while bytes.len() < end + length {
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buffer[..n]);
                }
                requests.push(serde_json::from_slice::<serde_json::Value>(&bytes[end..end + length]).unwrap());
                let body = format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"choices":[{"delta":{"content":response.as_str().map(str::to_owned).unwrap_or_else(|| response.to_string())}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"stop"}]}));
                let header = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            }
            requests
        });
        let mut config = Config::parse_from(["R", "--base-url", &format!("http://{address}/v1"), "--model", "test-planner", "--workspace", root.path().to_str().unwrap()]);
        config.trace_file = Some(root.path().join("clarification-trace.jsonl"));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(config, tx);
        for (index, input) in ["/plan 改进项目", "重试", "2", "只读检查，不修改文件", "只读检查 SPEC.md 中全部公共接口的文档完整性", "确认"].into_iter().enumerate() {
            app.input = input.into();
            let previous_id = app.request_id;
            app.submit();
            assert_eq!(app.planning_active, index != 2);
            assert_eq!(app.operation_mode(), "PLAN");
            if index == 0 {
                // Submitting while the request is active must retain the input.
                app.input = "稍后补充".into();
                app.submit();
                assert_eq!(app.input, "稍后补充");
            }
            if index == 2 {
                assert_eq!(app.request_id, previous_id, "已有问题应直接逐题展示，不重新请求模型");
                assert!(app.generation.is_none());
                assert!(rx.try_recv().is_err());
            } else {
                let update = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
                app.update(update);
            }
            let content = &app.turns.last().unwrap().content;
            if index == 1 {
                assert!(content.contains("第 1/2 题"));
                assert!(content.contains("希望交付什么？"));
                assert!(!content.contains("成功标准是什么？"), "一次只能展示一个问题");
            } else if index == 2 {
                assert!(content.contains("第 2/2 题"));
                assert!(content.contains("成功标准是什么？"));
                assert!(!content.contains("希望交付什么？"));
            } else if index == 3 {
                assert!(content.contains("追加 1 个问题，总计 3 题"));
                assert!(content.contains("第 3/3 题"));
            } else if index == 4 {
                assert!(content.contains("已回答 3/3 题"));
            }
            if index < 5 {
                assert!(app.plan.is_none());
                assert!(app.plan_model_offer.is_none());
                assert!(!root.path().join(".r-agent/plan.json").exists());
                assert_eq!(app.planning_dialogue.as_ref().unwrap().ready, index == 4);
            }
            if index == 0 { assert!(app.status.contains("需求澄清失败")); }
        }
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 8, "格式修正最多两次，末轮非JSON应自动恢复");
        for request in &requests { assert_eq!(request["response_format"], json!({"type":"json_object"})); }
        for index in [1, 2, 6] {
            assert!(requests[index]["messages"].as_array().unwrap().iter().all(|m| !m["content"].as_str().unwrap().contains("无效初始回答") && !m["content"].as_str().unwrap().contains("无效末轮回答")), "无效响应不得进入修正请求");
        }
        let final_messages = requests[7]["messages"].as_array().unwrap();
        for text in ["改进项目", "交付接口文档", "只读检查，不修改文件", "只读检查 SPEC.md 中全部公共接口的文档完整性", "确认"] {
            assert!(final_messages.iter().any(|m| m["role"] == "user" && m["content"] == text));
        }
        assert!(final_messages.iter().any(|m| m["role"] == "assistant" && m["content"].as_str().unwrap().contains("需求理解")));
        let first_question = final_messages.iter().position(|m| m["role"] == "assistant" && m["content"].as_str().unwrap().contains("希望交付什么？")).unwrap();
        assert_eq!(final_messages[first_question + 1]["content"], "交付接口文档");
        assert!(final_messages[first_question + 2]["content"].as_str().unwrap().contains("成功标准是什么？"));
        assert_eq!(final_messages[first_question + 3]["content"], "只读检查，不修改文件");
        assert!(app.planning_dialogue.is_none());
        assert!(app.plan.is_some());
        assert!(root.path().join(".r-agent/plan.json").exists());
        assert!(!app.workflow_active, "生成计划仍须保留原有执行选择流程");
        let trace = std::fs::read_to_string(root.path().join("clarification-trace.jsonl")).unwrap();
        assert!(trace.contains("clarification_rejected"));
        for text in ["无效初始回答", "无效末轮回答", "交付接口文档", "只读检查，不修改文件"] { assert!(!trace.contains(text), "默认 trace 不得包含正文"); }
    }

    #[tokio::test]
    async fn plan_options_resolve_numbers_and_accept_custom_numeric_answers() {
        let root = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = root.path().to_path_buf();
        let mut dialogue = PlanningDialogue::default();
        let text = dialogue.accept_intent(crate::workflow::Intent {
            summary: "选择需求范围".into(),
            questions: (1..=4).map(|i| crate::workflow::Question {
                prompt: format!("问题{i}"), options: vec!["第一种范围".into(), "第二种范围".into(), "第三种范围".into()],
            }).collect(),
        });
        assert!(text.contains("第 1/4 题"));
        assert!(text.contains("1. 第一种范围\n2. 第二种范围\n3. 第三种范围\n4. 自定义"));
        app.planning_dialogue = Some(dialogue);
        app.input = "5".into();
        app.submit();
        assert_eq!(app.input, "5");
        assert_eq!(app.planning_dialogue.as_ref().unwrap().answered_questions, 0);
        assert!(app.status.contains("无效选项"));
        for (input, expected, answered) in [("3", "第三种范围", 1), ("1", "第一种范围", 2)] {
            app.input = input.into();
            app.submit();
            let dialogue = app.planning_dialogue.as_ref().unwrap();
            assert_eq!(dialogue.messages[dialogue.messages.len() - 2], Message::User(expected.into()));
            assert_eq!(dialogue.answered_questions, answered);
            assert!(app.generation.is_none());
        }
        let before = app.planning_dialogue.as_ref().unwrap().messages.len();
        app.input = "4".into();
        app.submit();
        let dialogue = app.planning_dialogue.as_ref().unwrap();
        assert!(dialogue.custom_answer);
        assert_eq!(dialogue.messages.len(), before);
        assert_eq!(dialogue.answered_questions, 2);
        assert!(app.input.is_empty());
        app.input = "42".into();
        app.submit();
        let dialogue = app.planning_dialogue.as_ref().unwrap();
        assert!(!dialogue.custom_answer);
        assert_eq!(dialogue.messages[dialogue.messages.len() - 2], Message::User("42".into()));
        assert_eq!(dialogue.answered_questions, 3);
        assert!(app.turns.last().unwrap().content.contains("第 4/4 题"));
        app.cancel();
        assert!(app.planning_dialogue.is_none());
    }

    #[tokio::test]
    async fn plan_cancellation_clear_and_stale_updates_do_not_reuse_dialogue() {
        let root = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = root.path().to_path_buf();
        app.input = "/plan 初始目标".into();
        app.submit();
        let old_id = app.request_id;
        app.cancel();
        assert!(app.planning_dialogue.is_none());
        assert!(app.generation.is_none());
        app.input = "/plan 新目标".into();
        app.submit();
        app.update(Update::Clarified(old_id, Ok(crate::workflow::Intent { summary: "过期结果".into(), questions: vec![] })));
        assert!(!app.planning_dialogue.as_ref().unwrap().ready);
        assert!(app.planning_active);
        if let Some(job) = &app.generation { job.abort(); }
        app.update(Update::Clarified(app.request_id, Ok(crate::workflow::Intent { summary: "新需求".into(), questions: vec![] })));
        app.input = "/project/api".into();
        app.submit();
        let dialogue = app.planning_dialogue.as_ref().unwrap();
        assert!(!dialogue.ready, "纠正需求必须重新澄清");
        assert_eq!(dialogue.messages.last(), Some(&Message::User("/project/api".into())), "绝对路径也可作为澄清回答");
        app.cancel();
        app.planning_dialogue = Some(PlanningDialogue::default());
        app.cancel();
        assert!(app.planning_dialogue.is_none(), "等待回答时 Esc 也能退出");
        app.planning_dialogue = Some(PlanningDialogue::default());
        app.input = "/clear".into();
        app.submit();
        assert!(app.planning_dialogue.is_none());
    }

    #[tokio::test]
    async fn review_command_builds_fixed_dag_and_starts_three_workers() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("demo.py"), "def run():\n    return 1\n").unwrap();
        let mut config = Config::parse_from([
            "R",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--workspace",
            root.path().to_str().unwrap(),
        ]);
        config.mcp_config = None;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(config, tx);
        app.input = "/review".into();
        assert!(!app.submit());
        assert!(app.planning_active);
        let update = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&update,Update::Reviewed(_,Ok(plan)) if plan.nodes.len()==4));
        app.update(update);
        assert!(app.workflow_active);
        assert_eq!(app.operation_mode(), "REVIEW DAG");
        assert_eq!(app.turns.last().unwrap().model.split(", ").count(), 3);
        assert!(app
            .plan
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .all(|n| n.review.is_some()));
        app.generation.take().unwrap().abort();
    }

    #[test]
    fn resume_restores_conversation_and_clear_keeps_old_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = dir.path().to_path_buf();
        app.attach_session(Session::new(dir.path()).unwrap());
        let original_id = app.session.as_ref().unwrap().id.clone();
        app.history.push(Message::User("任务".into()));
        app.turns.push(Turn { prompt: "任务".into(), content: "结果".into(), ..Turn::default() });
        app.save_session();
        app.input = "/clear".into(); app.submit();
        assert_ne!(app.session.as_ref().unwrap().id, original_id);
        assert!(app.history.is_empty());
        app.input = "/resume".into(); app.submit();
        assert_eq!(app.session_choices.len(), 1);
        app.select_session();
        assert_eq!(app.session.as_ref().unwrap().id, original_id);
        assert_eq!(std::fs::read_dir(dir.path().join(".r-agent/sessions")).unwrap().count(), 1);
        assert_eq!(app.history, vec![Message::User("任务".into())]);
        assert_eq!(app.turns[0].content, "结果");
    }

    #[test]
    fn skills_command_lists_installed_skill_without_model_call() {
        let workspace = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("SKILL.md"), "---\nname: review\ndescription: Review code when asked.\n---\nRead changes.").unwrap();
        crate::skills::install(workspace.path(), source.path().to_str().unwrap(), false).unwrap();
        let mut app = app();
        app.config.workspace = workspace.path().to_path_buf();
        app.input = "/skills".into();
        app.submit();
        assert!(app.turns.last().unwrap().content.contains("review · Review code when asked."));
        assert!(app.generation.is_none());
    }

    #[tokio::test]
    async fn skill_install_command_does_not_start_agent() {
        let workspace = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("SKILL.md"), "---\nname: sample\ndescription: Handle sample tasks.\n---\nDo the task.").unwrap();
        let mut config = Config::parse_from(["R"]);
        config.workspace = workspace.path().to_path_buf();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(config, tx);
        app.input = format!("/skill install {}", source.path().display());
        app.submit();
        assert!(app.generation.is_none());
        let update = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        app.update(update);
        assert!(app.status.contains("已安装技能 sample"));
        assert!(crate::skills::find(workspace.path(), "sample").is_ok());
    }

    #[tokio::test]
    async fn resume_refuses_unverified_effects_and_accepts_stopped_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = dir.path().to_path_buf();
        let model = app.config.model.clone();
        app.models = vec![model.clone()];
        let plan = crate::workflow::Plan { goal: "demo".into(), nodes: vec![crate::workflow::Node { id: "n1".into(), task: "work".into(), depends_on: vec![], kind: crate::workflow::NodeKind::Observe, acceptance: vec![crate::verification::Check::Read { path: "SPEC.md".into() }], outputs: Default::default(), inputs: Default::default(),
                review: None }] };
        app.plan = Some(plan.clone());
        let mut progress = crate::workflow::Progress { plan, nodes: std::collections::HashMap::new(), schema_version: crate::node_state::PROGRESS_SCHEMA };
        progress.nodes.insert("n1".into(), crate::workflow::NodeProgress { state: "needs_review".into(), result: Some("shell result unknown".into()), model: None, verification: None, data: None });
        progress.save(dir.path()).unwrap();
        app.input = format!("/autopilot resume {model}");
        app.submit();
        assert!(app.generation.is_none());
        progress.nodes.get_mut("n1").unwrap().state = "failed".into();
        progress.schema_version = 0;
        progress.save(dir.path()).unwrap();
        app.submit();
        assert!(app.generation.is_none(), "旧版 failed 不能视为无副作用");
        progress.nodes.get_mut("n1").unwrap().state = "stopped".into();
        progress.schema_version = crate::node_state::PROGRESS_SCHEMA;
        progress.save(dir.path()).unwrap();
        app.submit();
        assert!(app.workflow_active);
        app.generation.take().unwrap().abort();
    }

    #[tokio::test]
    async fn stopping_autopilot_sends_cancel_and_keeps_scheduler_alive_for_checkpoint() {
        let mut app = app();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        app.workflow_active = true;
        app.auto_cancel = Some(cancel_tx);
        app.auto_controls.insert("n1".into(), control_tx);
        app.generation = Some(tokio::spawn(async { std::future::pending::<()>().await }));
        app.cancel();
        assert!(*cancel_rx.borrow());
        assert!(matches!(control_rx.try_recv(), Ok(Control::Cancel)));
        assert!(app.generation.is_some(), "调度器要继续运行以保存停止状态");
        app.generation.take().unwrap().abort();
    }

    #[test]
    fn autopilot_does_not_count_install_instructions_as_a_completed_run() {
        let answer = "在能联网的环境里安装依赖后运行即可自检：\n预期输出 Hello。\n✅ 测试通过。\n如果你希望，我可以增加 fallback。";
        assert!(incomplete_autopilot_result("运行 LangGraph demo", answer, &[]).is_some());
        assert!(incomplete_autopilot_result("设计 demo", "AUTOPILOT_BLOCKED: 缺少依赖", &[]).is_some());
        let history = vec![Message::tool_result("execute_shell", crate::message::ToolOutcome::Success(json!({"exit_code":0,"stdout":"ok"})))];
        assert!(incomplete_autopilot_result("运行 LangGraph demo", "实际运行并验证：成功", &history).is_none());
        assert!(incomplete_autopilot_result("运行 LangGraph demo", "预期输出如下，测试通过", &[]).is_some());
    }

    #[test]
    fn autopilot_approves_shell_and_mcp_and_prompts_for_rm() {
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.update(Update::AutoControl(app.request_id, "n1".into(), tx));
        app.update(Update::AutoEvent(app.request_id, "n1".into(), AgentEvent::Approval {
            token: 1, tool: "execute_shell".into(), target: "workspace".into(), preview: "Shell 命令：python demo.py".into(),
        }));
        assert!(matches!(rx.try_recv(), Ok(Control::Approve { token: 1, allow: true })));
        assert!(app.approval.is_none());
        app.update(Update::AutoEvent(app.request_id, "n1".into(), AgentEvent::Approval {
            token: 2, tool: "execute_shell".into(), target: "workspace".into(), preview: "Shell 命令：rm -rf output".into(),
        }));
        assert!(rx.try_recv().is_err());
        assert_eq!(app.approval.as_ref().unwrap().token, 2);
        app.update(Update::AutoEvent(app.request_id, "n1".into(), AgentEvent::Approval {
            token: 3, tool: "mcp_call".into(), target: "blender / get_scene_info".into(), preview: "{}".into(),
        }));
        assert!(matches!(rx.try_recv(), Ok(Control::Approve { token: 3, allow: true })));
        assert_eq!(app.approval.as_ref().unwrap().token, 2);
    }

    #[test]
    fn autopilot_only_prompts_for_deletion_commands() {
        for command in ["rm -rf build", "rmdir tmp", "find . -delete", "python -c 'os.remove(\"x\")'", "git clean -fd"] {
            assert!(requires_manual_approval("execute_shell", command), "{command}");
        }
        for command in ["python demo.py", "cargo build", "mkdir output", "cp a b"] {
            assert!(!requires_manual_approval("execute_shell", command), "{command}");
        }
        assert!(!requires_manual_approval("write_file", "rm -rf build"));
    }

    #[test]
    fn shift_tab_auto_mode_approves_pending_regular_tool() {
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.controls = Some(tx);
        app.approval = Some(PendingApproval { token: 7, tool: "mcp_call".into(), target: "blender / get_scene_info".into(), preview: "{}".into(), scroll: 0, max_scroll: 0 });
        terminal_event(&mut app, Event::Key(crossterm::event::KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))).unwrap();
        assert!(app.auto_mode);
        assert!(app.approval.is_none());
        assert!(matches!(rx.try_recv(), Ok(Control::Approve { token: 7, allow: true })));
    }

    #[tokio::test]
    async fn auto_mode_approves_new_regular_tool_without_prompt() {
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.controls = Some(tx);
        app.auto_mode = true;
        app.generation = Some(tokio::spawn(std::future::pending()));
        let id = app.request_id;
        app.update(Update::Agent(id, AgentEvent::Approval {
            token: 9,
            tool: "mcp_call".into(),
            target: "blender / get_scene_info".into(),
            preview: "{}".into(),
        }));
        assert!(app.approval.is_none());
        assert!(matches!(rx.try_recv(), Ok(Control::Approve { token: 9, allow: true })));
    }

    #[test]
    fn auto_mode_explains_y_without_pending_approval() {
        let mut app = app();
        app.auto_mode = true;
        app.turns.push(Turn { content: "我现在写入 index.html，等待你确认".into(), ..Turn::default() });
        app.input = "y".into();
        app.submit();
        assert!(app.generation.is_none());
        assert!(app.status.contains("没有待审批操作"));
    }

    #[tokio::test]
    async fn plan_offer_accepts_two_maas_models_or_opens_multi_picker() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = dir.path().to_path_buf();
        app.maas_models = vec!["021SFM-236B-Instruct".into(), "DeepSeek-V4-Flash".into(), "DeepSeek-V4.1-Flash".into()];
        app.models = app.maas_models.clone();
        let preferred = app.default_maas_models();
        assert_eq!(preferred, vec!["DeepSeek-V4.1-Flash", "DeepSeek-V4-Flash"]);
        app.plan = Some(crate::workflow::Plan { goal: "demo".into(), nodes: vec![crate::workflow::Node { id: "n1".into(), task: "work".into(), depends_on: vec![], kind: crate::workflow::NodeKind::Observe, acceptance: vec![crate::verification::Check::Read { path: "SPEC.md".into() }], outputs: Default::default(), inputs: Default::default(),
                review: None }] });
        app.plan_model_offer = Some(preferred.clone());
        app.auto_model_selection = preferred.iter().cloned().collect();
        terminal_event(&mut app, arrow(KeyCode::Tab)).unwrap();
        assert_eq!(app.picker_kind, PickerKind::AutopilotModels);
        assert_eq!(app.auto_model_selection.len(), 2);
        terminal_event(&mut app, key(' ')).unwrap();
        assert_eq!(app.auto_model_selection.len(), 1);
        app.picker = None;
        terminal_event(&mut app, arrow(KeyCode::Enter)).unwrap();
        assert!(app.workflow_active, "Enter 必须接受默认两个模型并启动");
        assert_eq!(app.turns.last().unwrap().model, preferred.join(", "));
        app.generation.take().unwrap().abort();
    }

    #[tokio::test]
    async fn plan_offer_no_opens_picker_instead_of_chat() {
        let mut app = app();
        app.plan = Some(crate::workflow::Plan { goal: "demo".into(), nodes: vec![crate::workflow::Node { id: "n1".into(), task: "work".into(), depends_on: vec![], kind: crate::workflow::NodeKind::Observe, acceptance: vec![crate::verification::Check::Read { path: "SPEC.md".into() }], outputs: Default::default(), inputs: Default::default(),
                review: None }] });
        app.models = vec![app.config.model.clone()];
        app.plan_model_offer = Some(vec![app.config.model.clone()]);
        app.input = "n".into();
        app.submit();
        assert_eq!(app.picker_kind, PickerKind::AutopilotModels);
        assert!(app.generation.is_none());
    }

    #[tokio::test]
    async fn multi_picker_starts_selected_models() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = dir.path().to_path_buf();
        app.maas_models = vec!["DeepSeek-V4.1-Flash".into(), "DeepSeek-V4-Flash".into()];
        app.models = app.maas_models.clone();
        app.plan = Some(crate::workflow::Plan { goal: "demo".into(), nodes: vec![crate::workflow::Node { id: "n1".into(), task: "work".into(), depends_on: vec![], kind: crate::workflow::NodeKind::Observe, acceptance: vec![crate::verification::Check::Read { path: "SPEC.md".into() }], outputs: Default::default(), inputs: Default::default(),
                review: None }] });
        app.plan_model_offer = Some(app.maas_models.clone());
        app.auto_model_selection = app.maas_models.iter().cloned().collect();
        terminal_event(&mut app, arrow(KeyCode::Tab)).unwrap();
        terminal_event(&mut app, key(' ')).unwrap();
        terminal_event(&mut app, arrow(KeyCode::Enter)).unwrap();
        assert!(app.workflow_active);
        assert_eq!(app.turns.last().unwrap().model, "DeepSeek-V4-Flash");
        app.generation.take().unwrap().abort();
    }

    #[tokio::test]
    async fn pasted_autopilot_command_uses_saved_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = app();
        app.config.workspace = dir.path().to_path_buf();
        app.models = vec!["DeepSeek-V4.1-Flash".into(), "DeepSeek-V4-Flash".into()];
        app.plan = Some(crate::workflow::Plan { goal: "demo".into(), nodes: vec![crate::workflow::Node { id: "n1".into(), task: "read docs".into(), depends_on: vec![], kind: crate::workflow::NodeKind::Observe, acceptance: vec![crate::verification::Check::Read { path: "SPEC.md".into() }], outputs: Default::default(), inputs: Default::default(),
                review: None }] });
        app.input = "│/autopilot  DeepSeek-V4.1-Flash, DeepSeek-V4-Flash".into();
        assert!(!app.submit());
        assert!(app.workflow_active, "必须进入 DAG 调度，而不是普通聊天");
        assert!(app.turns.last().unwrap().prompt.starts_with("Autopilot："));
        app.generation.take().unwrap().abort();
    }

    #[test]
    fn showcase_layout_renders_pixel_corgi_and_terminal() {
        let mut app = app();
        app.monitor_models = vec![MonitorModel { name: "DeepSeek-V4-Flash".into(), availability: 99.3, latency_ms: 185.0 }];
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("KORGI / R-AGENT"));
        assert!(screen.contains("PROJECT STATUS"));
        assert!(screen.contains("TERMINAL OUTPUT"));
        assert!(screen.contains("MaaS · 近24小时"));
        assert!(screen.contains("DeepSeek-V4-Flash"));
        assert!(screen.contains("KORGI DEV TERMINAL"));
        assert!(screen.find("TERMINAL OUTPUT").unwrap() < screen.find("PROJECT STATUS").unwrap());
        let buffer = terminal.backend().buffer();
        let mut sprite_cells = 0;
        let mut rows = Vec::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                if matches!(cell.symbol(), "▀" | "▄") { sprite_cells += 1; }
                if std::env::var_os("R_AGENT_VISUAL_PREVIEW").is_some() {
                    let rgb = |color: ratatui::style::Color| match color {
                        ratatui::style::Color::Rgb(r, g, b) => [r, g, b],
                        _ => [220, 220, 220],
                    };
                    rows.push(serde_json::json!([x, y, cell.symbol(), rgb(cell.fg), rgb(cell.bg)]));
                }
            }
        }
        assert!(sprite_cells > 40, "大屏模式应显示缩小后的彩色像素柯基");
        if std::env::var_os("R_AGENT_VISUAL_PREVIEW").is_some() {
            std::fs::write("/tmp/r-agent-tui-preview.json", serde_json::to_vec(&rows).unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn compact_corgi_blinks_briefly_during_thinking_and_replying() {
        let mut app = app();
        app.generation = Some(tokio::spawn(std::future::pending()));
        let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
        app.phase = Some("正在思考");
        app.phase_at = Instant::now() - Duration::from_millis(2_000);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(screen_text(&terminal).contains("- Y -"));
        app.phase = Some("正在回复");
        app.phase_at = Instant::now() - Duration::from_millis(1_600);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(screen_text(&terminal).contains("- Y -"));
        app.phase_at = Instant::now();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(terminal.backend().buffer()[(11, 1)].symbol(), "\\");
        app.phase_at = Instant::now() - Duration::from_millis(350);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(terminal.backend().buffer()[(11, 1)].symbol(), "/");
        app.generation.take().unwrap().abort();
    }

    #[tokio::test]
    async fn one_line_header_animates_in_small_terminals() {
        let mut app = app();
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.phase = Some("正在回复");
        let mut terminal = Terminal::new(TestBackend::new(42, 14)).unwrap();
        app.phase_at = Instant::now();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(screen_text(&terminal).contains("U^.^U"));
        app.phase_at = Instant::now() - Duration::from_millis(350);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(screen_text(&terminal).contains("U^o^U"));
        app.generation.take().unwrap().abort();
    }

    #[test]
    fn dragging_into_sidebar_keeps_selection_and_copy_menu_in_output() {
        let mut app = app();
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let mouse = |kind, column, row| Event::Mouse(event::MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
        terminal_event(&mut app, mouse(MouseEventKind::Down(event::MouseButton::Left), 4, 8)).unwrap();
        terminal_event(&mut app, mouse(MouseEventKind::Drag(event::MouseButton::Left), 110, 10)).unwrap();
        terminal_event(&mut app, mouse(MouseEventKind::Up(event::MouseButton::Left), 110, 10)).unwrap();
        assert!(app.selection.unwrap().1.x < app.chat_area.right());
        terminal_event(&mut app, mouse(MouseEventKind::Down(event::MouseButton::Right), 110, 10)).unwrap();
        assert!(app.copy_menu.unwrap().right() <= app.chat_area.right());
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(screen_text(&terminal).contains("复制选中内容"));
    }

    #[test]
    fn dragged_output_selection_extracts_only_selected_text() {
        let mut app = app();
        app.turns.push(Turn { content: "**COPY_TARGET_42**".into(), ..Turn::default() });
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = app.screen_buffer.as_ref().unwrap();
        let (x, y) = (app.chat_area.y + 1..app.chat_area.bottom() - 1)
            .flat_map(|y| (app.chat_area.x + 1..app.chat_area.right() - 15).map(move |x| (x, y)))
            .find(|&(x, y)| buffer[(x, y)].symbol() == "C" && buffer[(x + 1, y)].symbol() == "O")
            .unwrap();
        let mouse = |kind, column, row| Event::Mouse(event::MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
        terminal_event(&mut app, mouse(MouseEventKind::Down(event::MouseButton::Left), x, y)).unwrap();
        terminal_event(&mut app, mouse(MouseEventKind::Drag(event::MouseButton::Left), x + 13, y)).unwrap();
        terminal_event(&mut app, mouse(MouseEventKind::Up(event::MouseButton::Left), x + 13, y)).unwrap();
        assert_eq!(app.selected_text().unwrap(), "COPY_TARGET_42");
        assert_eq!(app.turns[0].content, "**COPY_TARGET_42**");
    }

    #[test]
    fn workspace_label_resolves_default_dot_to_current_folder() {
        let mut app = app();
        app.config.workspace = ".".into();
        let cwd = std::env::current_dir().unwrap();
        let expected = cwd.file_name().unwrap().to_string_lossy();
        assert_eq!(app.workspace_label(), expected);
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
    async fn workflow_steer_reaches_active_nodes_and_retains_input_between_nodes() {
        let mut app = app();
        app.workflow_active = true;
        let root = tempfile::tempdir().unwrap();
        app.config.workspace = root.path().into();
        app.plan = Some(crate::workflow::Plan { goal: "steer test".into(), nodes: vec![] });
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.input = "补充：报告简洁".into();
        app.submit();
        assert_eq!(app.input, "补充：报告简洁");
        let (a, mut ar) = mpsc::unbounded_channel();
        let (b, mut br) = mpsc::unbounded_channel();
        app.auto_controls.insert("performance".into(), a);
        app.auto_controls.insert("functional".into(), b);
        app.submit();
        for rx in [&mut ar, &mut br] {
            assert!(matches!(rx.try_recv().unwrap(), Control::Steer(text) if text == "补充：报告简洁"));
        }
        assert!(app.input.is_empty());
        assert!(app.status.contains("2 个"));
    }

    #[tokio::test]
    async fn ignores_old_run_events_and_keeps_observations_from_current_run() {
        let mut app = app();
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.request_id = 2;
        app.update(Update::Agent(
            1,
            AgentEvent::History(vec![Message::User("stale".into())]),
        ));
        assert!(app.history.is_empty());
        app.update(Update::Agent(
            2,
            AgentEvent::History(vec![Message::tool_result(
                "actual",
                ToolOutcome::Success(json!({})),
            )]),
        ));
        assert!(matches!(&app.history[0], Message::ToolResult { name, .. } if name == "actual"));
    }

    #[tokio::test]
    async fn tool_stream_is_literal_persistent_and_ignores_stale_runs() {
        let mut app = app();
        app.turns.push(Turn::default());
        app.generation = Some(tokio::spawn(std::future::pending()));
        app.request_id = 2;
        let event = || AgentEvent::ToolOutput { tool: "execute_shell".into(), chunk: crate::tools::OutputChunk { stream: crate::tools::OutputStream::Stderr, text: "**literal tool log**\n".into() } };
        app.update(Update::Agent(1, event()));
        assert!(app.turns[0].tool_output.is_empty());
        app.update(Update::Agent(2, event()));
        app.update(Update::Agent(2, AgentEvent::Reset));
        assert!(app.turns[0].content.is_empty());
        assert!(app.history.is_empty());
        assert!(app.turns[0].tool_output.contains("[execute_shell stderr]"));
        let saved = DisplayTurn::from(&app.turns[0]);
        assert!(Turn::from(saved).tool_output.contains("**literal tool log**"));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
        assert!(screen.contains("**literal tool log**"));
    }

    #[test]
    fn each_turn_shows_its_own_runtime_after_completion() {
        let mut app = app();
        app.turns.push(Turn { prompt: "first".into(), model: "model".into(), duration_ms: Some(1_200), ..Turn::default() });
        app.turns.push(Turn { prompt: "second".into(), model: "model".into(), started_at: Some(Instant::now() - Duration::from_secs(65)), ..Turn::default() });
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("耗时 1.2s"));
        assert!(screen.contains("运行中 1m 5s"));
        app.turns[1].finish();
        let restored = Turn::from(DisplayTurn::from(&app.turns[1]));
        assert!(restored.started_at.is_none());
        assert!(restored.duration_ms.unwrap() >= 65_000);
    }

    #[test]
    fn final_answer_stays_visible_below_long_tool_output() {
        let mut app = app();
        app.turns.push(Turn {
            content: "FINAL_DELIVERABLE_MARKER".into(),
            tool_output: (0..120).map(|i| format!("shell line {i}\n")).collect(),
            ..Turn::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains("FINAL_DELIVERABLE_MARKER"));
        assert!(!screen.contains("shell line 0"));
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
        app.history.push(Message::User("hello".into()));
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
        app.picker_kind = PickerKind::Commands;
        app.picker = Some(ListState::default());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
    }

    #[test]
    fn merge_provider_models_lists_all_three_providers() {
        let mut app = app();
        app.config.provider = crate::config::Provider::Maas;
        app.models.clear();
        app.merge_provider_models();
        assert!(app.models.iter().any(|m| m.starts_with("MiMo · ")));
        assert!(app.models.iter().any(|m| m == "DeepSeek · deepseek-chat"));
        assert!(app
            .models
            .iter()
            .any(|m| m == "DeepSeek · deepseek-reasoner"));
        // MaaS 激活时不注入 MaaS 前缀条目（拉取条目已是裸 id）
        assert!(!app.models.iter().any(|m| m.starts_with("MaaS · ")));
        // 离开 MaaS 后才注入已知的 MaaS 条目
        app.config.provider = crate::config::Provider::Mimo;
        app.merge_provider_models();
        assert!(app.models.iter().any(|m| m.starts_with("MaaS · ")));
    }

    #[test]
    fn merge_provider_models_appends_prefixed_entries_after_active_models() {
        // tui_smoke 顺序不变量：拉取条目留在列表前部，注入条目只能追加。
        let mut app = app();
        app.models = vec!["First".into(), "Second".into()];
        app.merge_provider_models();
        assert_eq!(app.models[0], "First");
        assert_eq!(app.models[1], "Second");
        assert!(app.models.len() > 2);
        assert!(app.models[2..].iter().all(|m| m.contains(" · ")));
    }

    #[test]
    fn select_model_switches_to_deepseek_with_key_and_guards_without() {
        let mut app = app();
        app.config.provider = crate::config::Provider::Maas;
        app.deepseek_profile.api_key = None;
        app.models = vec!["DeepSeek · deepseek-reasoner".into()];
        let mut state = ListState::default();
        state.select(Some(0));
        app.picker = Some(state);
        app.select_model();
        assert!(app.status.contains("DEEPSEEK_API_KEY"));
        assert_eq!(app.config.provider, crate::config::Provider::Maas);
        assert!(app.picker.is_some());

        app.deepseek_profile.api_key = Some("ds-key".into());
        app.select_model();
        assert_eq!(app.config.provider, crate::config::Provider::DeepSeek);
        assert_eq!(app.config.model, "deepseek-reasoner");
        assert_eq!(app.config.api_key.as_deref(), Some("ds-key"));
        assert!(app.picker.is_none());
    }

    #[test]
    fn select_model_three_way_stash_round_trip() {
        fn pick(app: &mut App, index: usize) {
            let mut state = ListState::default();
            state.select(Some(index));
            app.picker = Some(state);
            app.select_model();
        }
        let mut app = app();
        app.config.provider = crate::config::Provider::Maas;
        app.config.base_url = "http://maas.example".into();
        app.config.api_key = Some("maas-key".into());
        app.config.model = "maas-model".into();
        app.deepseek_profile.base_url = "https://ds.example".into();
        app.deepseek_profile.api_key = Some("ds-key".into());
        app.mimo_profile.base_url = "https://mimo.example".into();
        app.mimo_profile.api_key = Some("mimo-key".into());
        app.models = vec![
            "MaaS · maas-model".into(),
            "DeepSeek · deepseek-chat".into(),
            "MiMo · mimo-v2.6-pro".into(),
        ];

        // MaaS → DeepSeek：stash MaaS 槽位，载入 DeepSeek 槽位
        pick(&mut app, 1);
        assert_eq!(app.config.provider, crate::config::Provider::DeepSeek);
        assert_eq!(app.config.base_url, "https://ds.example");
        assert_eq!(app.config.api_key.as_deref(), Some("ds-key"));
        assert_eq!(app.maas_profile.base_url, "http://maas.example");
        assert_eq!(app.maas_profile.api_key.as_deref(), Some("maas-key"));

        // DeepSeek → MiMo：切换前改动的 DeepSeek 状态必须被 stash 捕获
        app.config.api_key = Some("ds-key-2".into());
        pick(&mut app, 2);
        assert_eq!(app.config.provider, crate::config::Provider::Mimo);
        assert_eq!(app.config.base_url, "https://mimo.example");
        assert_eq!(app.config.api_key.as_deref(), Some("mimo-key"));
        assert_eq!(app.deepseek_profile.api_key.as_deref(), Some("ds-key-2"));

        // MiMo → MaaS：回到最初槽位
        pick(&mut app, 0);
        assert_eq!(app.config.provider, crate::config::Provider::Maas);
        assert_eq!(app.config.base_url, "http://maas.example");
        assert_eq!(app.config.api_key.as_deref(), Some("maas-key"));
    }

    #[test]
    fn update_models_prefixes_fetched_ids_with_active_provider() {
        let mut deepseek_app = app();
        deepseek_app.config.provider = crate::config::Provider::DeepSeek;
        deepseek_app.update(Update::Models(Ok(vec!["alpha".into(), "beta".into()])));
        assert_eq!(deepseek_app.models[0], "DeepSeek · alpha");
        assert_eq!(deepseek_app.models[1], "DeepSeek · beta");

        let mut maas_app = app();
        maas_app.config.provider = crate::config::Provider::Maas;
        maas_app.update(Update::Models(Ok(vec!["alpha".into(), "beta".into()])));
        assert_eq!(maas_app.models[0], "alpha");
        assert_eq!(maas_app.models[1], "beta");
        assert_eq!(maas_app.maas_models, vec!["alpha".to_owned(), "beta".to_owned()]);
    }

    fn key(ch: char) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        ))
    }

    fn arrow(code: KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn slash_opens_command_picker_only_when_idle_and_empty() {
        let mut idle = app();
        assert!(!terminal_event(&mut idle, key('/')).unwrap());
        assert_eq!(idle.input, "/");
        assert!(idle.picker.is_some());
        assert_eq!(idle.picker_kind, PickerKind::Commands);
        assert_eq!(idle.picker.as_ref().unwrap().selected(), Some(0));

        // 非空输入不触发，按普通字符插入
        let mut filled = app();
        filled.input = "hello".into();
        filled.cursor = 5;
        terminal_event(&mut filled, key('/')).unwrap();
        assert!(filled.picker.is_none());
        assert_eq!(filled.input, "hello/");

        // 审批待定时不触发
        let mut awaiting = app();
        awaiting.approval = Some(PendingApproval {
            token: 1,
            tool: "write_file".into(),
            target: "x".into(),
            preview: String::new(),
            scroll: 0,
            max_scroll: 0,
        });
        terminal_event(&mut awaiting, key('/')).unwrap();
        assert!(awaiting.picker.is_none());
        assert_eq!(awaiting.input, "/");
    }

    #[test]
    fn typing_chars_filters_command_picker_and_continues_input() {
        // 模拟 tui_smoke 按字符发送 /model\r：字符必须落穿继续输入。
        let mut app = app();
        for ch in ['/', 'm', 'o', 'd', 'e', 'l'] {
            terminal_event(&mut app, key(ch)).unwrap();
        }
        assert!(app.picker.is_some());
        assert_eq!(app.command_matches(),vec!["/model"]);
        assert_eq!(app.input, "/model");
    }

    #[test]
    fn command_prefix_completion_supports_typing_paste_and_backspace() {
        let mut app=app();
        terminal_event(&mut app,key('/')).unwrap();terminal_event(&mut app,key('m')).unwrap();
        assert!(app.picker.is_some());assert_eq!(app.command_matches(),vec!["/model","/mouse"]);
        let mut terminal=Terminal::new(TestBackend::new(90,30)).unwrap();terminal.draw(|f|app.draw(f)).unwrap();
        let screen:String=terminal.backend().buffer().content.iter().map(|cell|cell.symbol()).collect();
        assert!(screen.contains("/model"));assert!(screen.contains("/mouse"));assert!(!screen.contains("/clear"));
        terminal_event(&mut app,key('z')).unwrap();assert!(app.picker.is_none());
        terminal_event(&mut app,arrow(KeyCode::Backspace)).unwrap();assert!(app.picker.is_some());
        terminal_event(&mut app,arrow(KeyCode::Down)).unwrap();terminal_event(&mut app,arrow(KeyCode::Tab)).unwrap();
        assert_eq!(app.input,"/mouse");assert!(app.picker.is_none());assert!(app.history.is_empty());
        app.reset_input();terminal_event(&mut app,Event::Paste("/m".into())).unwrap();
        assert!(app.picker.is_some());terminal_event(&mut app,arrow(KeyCode::Tab)).unwrap();assert_eq!(app.input,"/model");
        app.reset_input();terminal_event(&mut app,Event::Paste("/read ".into())).unwrap();assert!(app.picker.is_none());
    }

    #[test]
    fn command_picker_enter_fills_argument_prefix() {
        for prefix in ["/read ", "/steer ", "/next ", "/review "] {
            let mut app = app();
            terminal_event(&mut app, key('/')).unwrap();
            let downs = COMMANDS.iter().position(|c| *c == prefix.trim()).unwrap();
            for _ in 0..downs {
                terminal_event(&mut app, arrow(KeyCode::Down)).unwrap();
            }
            terminal_event(&mut app, arrow(KeyCode::Enter)).unwrap();
            assert!(app.picker.is_none());
            assert_eq!(app.input, prefix);
            assert_eq!(app.cursor, prefix.len());
            assert!(app.generation.is_none());
        }
    }

    #[test]
    fn command_picker_immediate_clear_executes() {
        let mut app = app();
        app.turns.push(Turn {
            prompt: "hi".into(),
            ..Turn::default()
        });
        app.history.push(Message::User("hi".into()));
        terminal_event(&mut app, key('/')).unwrap();
        terminal_event(&mut app, arrow(KeyCode::Down)).unwrap();
        terminal_event(&mut app, arrow(KeyCode::Down)).unwrap();
        terminal_event(&mut app, arrow(KeyCode::Enter)).unwrap();
        assert!(app.turns.is_empty());
        assert!(app.history.is_empty());
        assert_eq!(app.status, "已清空对话");
        assert!(app.picker.is_none());
        assert!(app.input.is_empty());
    }

    #[test]
    fn command_picker_quit_propagates_exit() {
        let mut app = app();
        terminal_event(&mut app, key('/')).unwrap();
        terminal_event(&mut app, arrow(KeyCode::Up)).unwrap(); // 环绕到 /quit
        assert!(terminal_event(&mut app, arrow(KeyCode::Enter)).unwrap());
    }

    #[test]
    fn command_picker_esc_keeps_slash_and_backspace_clears() {
        let mut escaped = app();
        terminal_event(&mut escaped, key('/')).unwrap();
        terminal_event(&mut escaped, arrow(KeyCode::Esc)).unwrap();
        assert!(escaped.picker.is_none());
        assert_eq!(escaped.input, "/");

        let mut backspaced = app();
        terminal_event(&mut backspaced, key('/')).unwrap();
        terminal_event(&mut backspaced, arrow(KeyCode::Backspace)).unwrap();
        assert!(backspaced.picker.is_none());
        assert!(backspaced.input.is_empty());
    }

    #[test]
    fn model_update_does_not_move_command_picker_selection() {
        let mut app = app();
        terminal_event(&mut app, key('/')).unwrap();
        app.update(Update::Models(Ok(vec!["m".into(); 40])));
        assert_eq!(app.picker.as_ref().unwrap().selected(), Some(0));
    }

    #[test]
    fn trace_command_toggles_default_file_and_reports_status() {
        let mut toggled = app();
        assert!(toggled.config.trace_file.is_none());
        toggled.input = "/trace".into();
        toggled.submit();
        let default_trace = toggled.config.workspace.join("r-agent-trace.jsonl");
        assert_eq!(
            toggled.config.trace_file.as_deref(),
            Some(default_trace.as_path())
        );
        assert!(toggled.status.contains("已开启"));
        toggled.input = "/trace".into();
        toggled.submit();
        assert!(toggled.config.trace_file.is_none());
        assert!(toggled.status.contains("已关闭"));

        // 以 --trace-file 启动的会话：第一次 /trace 是关闭
        let mut cli = app();
        cli.config.trace_file = Some(std::path::PathBuf::from("/tmp/cli.jsonl"));
        cli.input = "/trace".into();
        cli.submit();
        assert!(cli.config.trace_file.is_none());
        assert!(cli.status.contains("已关闭"));
    }

    #[tokio::test]
    async fn perf_command_exports_default_and_quoted_paths() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("r-agent-trace.jsonl");
        std::fs::write(&source, "{\"run_id\":\"r1\",\"ts_ms\":1000,\"step\":1,\"event\":\"model_request\",\"data\":{}}\n").unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(Config::parse_from(["r-agent"]), tx);
        app.config.workspace = dir.path().to_path_buf();
        app.config.trace_file = Some(source);
        app.input = "/perf".into();
        app.submit();
        assert!(app.perf_exporting);
        let update = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
        app.update(update);
        let output = dir.path().join("r-agent-perfetto.json");
        assert!(output.exists());
        assert!(app.status.contains("已导出"));
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&std::fs::read(&output).unwrap()).unwrap()["traceEvents"].as_array().unwrap().len(), 2);

        app.input = "/perf \"r-agent-trace.jsonl\" \"with spaces.json\"".into();
        app.submit();
        app.update(tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap());
        assert!(dir.path().join("with spaces.json").exists());
        assert!(!app.perf_exporting);
    }

    #[test]
    fn path_args_support_single_review_path_and_closed_quotes() {
        assert!(path_args(" ").unwrap().is_empty());
        assert_eq!(path_args(" 'input trace.jsonl' \"output trace.json\"").unwrap(), ["input trace.jsonl", "output trace.json"]);
        assert_eq!(path_args(" /outside/project").unwrap(), ["/outside/project"]);
        assert!(path_args(" 'unclosed").is_err());
    }

    #[test]
    fn autopilot_model_config_keeps_active_full_trace() {
        let mut app = app();
        app.config.workspace = std::path::PathBuf::from("/tmp/trace-workspace");
        app.config.trace_file = Some(std::path::PathBuf::from("/tmp/trace-workspace/r-agent-trace.jsonl"));
        app.config.trace_content = true;
        app.models.push(app.config.model.clone());
        let selected = app.config_for_model(&app.config.model).unwrap();
        assert_eq!(selected.workspace, app.config.workspace);
        assert_eq!(selected.trace_file, app.config.trace_file);
        assert!(selected.trace_content);
    }
}

