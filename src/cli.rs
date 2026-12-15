use crate::{
    agent::{self, Control, Event, Outcome},
    config::Config,
    session::{DisplayTurn, Session},
};
use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use crossterm::{
    event::{self, Event as TerminalEvent, KeyCode, KeyModifiers},
    terminal::{disable_raw_mode, enable_raw_mode},
};
use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::sync::mpsc;

fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch == '\n' || !ch.is_control())
        .collect()
}

fn default_mcp_config() -> Option<PathBuf> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })?;
    let path = config_dir.join("r-agent/mcp.json");
    path.exists().then_some(path)
}

enum Update {
    Event(Event),
    Done(Outcome),
}
struct ApprovalInput {
    token: u64,
    input: String,
}
struct RawGuard(bool);
impl Drop for RawGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = disable_raw_mode();
        }
    }
}

pub async fn run() -> Result<()> {
    let matches = Config::command().get_matches();
    let mut config = Config::from_arg_matches(&matches)?;
    config.initialize(&matches);
    if let Some(crate::diagnose::Command::Diagnose(args)) = config.command.clone() {
        return crate::diagnose::command(&config, args).await;
    }
    config.load_acceptance_policy()?;
    if config.mcp_config.is_none() {
        config.mcp_config = default_mcp_config();
    }
    if let Some(path)=&config.trace_summary {
        let summary=crate::trace_summary::inspect(path)?;
        if config.trace_summary_json {println!("{}",serde_json::to_string_pretty(&summary)?);}
        else {print!("{}",crate::trace_summary::markdown(&summary));}
        return Ok(());
    }
    if let Some(paths) = &config.perf {
        let [input, output] = paths.as_slice() else {
            unreachable!("clap 要求 --perf 恰好两个路径")
        };
        crate::trace::export_perfetto(input, output)?;
        println!("Perfetto trace: {}", output.display());
        return Ok(());
    }
    if config.operations
        || config.changes
        || config.reconcile_operation.is_some()
        || !config.resolve_operation.is_empty()
        || config.compensate_operation.is_some()
    {
        return crate::operation::command(&config).await;
    }
    if config.replay.is_some() {
        return crate::replay::run(&config).await;
    }
    if config.mcp_tools {
        let path = config.mcp_config.as_deref().context("未找到用户 MCP 配置，请创建 r-agent/mcp.json 或指定 --mcp-config")?;
        let workspace = config.workspace.canonicalize()?;
        let (client, failures) = crate::mcp::Client::discover(path, &workspace).await?;
        if let Some(catalog) = client.catalog_json() {
            let catalog: serde_json::Value = serde_json::from_str(&catalog)?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
        } else {
            println!("没有可用的 MCP 工具");
        }
        if !failures.is_empty() {
            anyhow::bail!("{}", failures.join("\n"));
        }
        return Ok(());
    }
    if config.sessions {
        for session in Session::list(&config.workspace)? {
            println!(
                "{}  {}  {}",
                session.id,
                session.updated_label(),
                session.title()
            );
        }
        return Ok(());
    }
    if config.skills {
        for skill in crate::skills::discover(&config.workspace)? {
            println!("{}  {}  {}", skill.name, skill.description, skill.dir.display());
        }
        return Ok(());
    }
    if let Some(source) = &config.install_skill {
        let skill = crate::skills::install(&config.workspace, source, config.global_skill)?;
        println!("已安装技能 {}：{}", skill.name, skill.dir.display());
        return Ok(());
    }
    let mut session = match &config.resume {
        Some(Some(id)) => Session::load(&config.workspace, id)?,
        Some(None) => crate::session::choose(&config.workspace)?,
        None if config.continue_session => Session::latest(&config.workspace)?,
        None => Session::new(&config.workspace)?,
    };
    if config.trace_file.is_none() {
        config.trace_file = Some(crate::trace::reset_default_trace(&config.workspace)?);
    }
    config.trace_content = true;
    if config.web_search.is_none() {
        let candidate = std::env::var("R_AGENT_WEB_SEARCH_PROBE")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".into());
        if !candidate.is_empty() {
            if let Some(url) = crate::tools::detect_web_search(&candidate).await {
                eprintln!("web_search 已自动启用：{url}");
                config.web_search = Some(url);
            }
        }
    }
    config.model_pool()?;
    let Some(prompt) = config.prompt.clone() else {
        return crate::tui::run(config, session).await;
    };
    let task_started_at = std::time::Instant::now();
    eprintln!("会话：{}", session.id);
    session.turns.push(DisplayTurn { status: Some(crate::task::Status::Running), prompt: prompt.clone(), model: config.model.clone(), ..DisplayTurn::default() });
    session.save()?;
    let show_reasoning = config.show_reasoning;
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let previous = session.history.clone();
    let worker = tokio::spawn(async move {
        let outcome = agent::run(config, previous, prompt, control_rx, |event| {
            let _ = tx.send(Update::Event(event));
        })
        .await;
        let _ = tx.send(Update::Done(outcome));
    });
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut approval: Option<ApprovalInput> = None;
    let mut raw = RawGuard(false);
    let result = async {
        loop {
            tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => { let _ = control_tx.send(Control::Cancel); }
                update = rx.recv() => match update.context("Agent 后台任务意外退出")? {
                    Update::Done(outcome) => {
                        let duration_ms = task_started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        session.history = outcome.history;
                        if let Some(turn) = session.turns.last_mut() {
                            turn.duration_ms = Some(duration_ms);
                            turn.status = Some(outcome.status);
                        }
                        if let Some(error) = &outcome.error {
                            if let Some(turn) = session.turns.last_mut() { turn.note = format!("{}：{error}", outcome.status.label()); }
                        }
                        session.save()?;
                        if raw.0 { disable_raw_mode()?; raw.0 = false; }
                        if session.turns.last().is_some_and(|t| !t.content.is_empty()) { writeln!(stdout)?; }
                        stdout.flush()?;
                        writeln!(stderr, "本轮耗时：{}", crate::session::format_duration_ms(duration_ms))?;
                        if let Some(error) = outcome.error {
                            anyhow::bail!("{}：{error}", outcome.status.label());
                        }
                        if outcome.status != crate::task::Status::Succeeded {
                            anyhow::bail!("{}", outcome.status.label());
                        }
                        return Ok(());
                    }
                    Update::Event(event) => match event {
                        Event::Content(text) => {
                            if let Some(turn) = session.turns.last_mut() { turn.content.push_str(&text); }
                            stdout.write_all(text.as_bytes())?; stdout.flush()?;
                        }
                        Event::ToolOutput { tool, chunk } => {
                            if let Some(turn) = session.turns.last_mut() { crate::tools::append_output(&mut turn.tool_output, &tool, &chunk); }
                            writeln!(stderr, "[{} {}]", terminal_text(&tool), chunk.stream.label())?;
                            stderr.write_all(terminal_text(&chunk.text.replace('\r', "\n")).as_bytes())?; stderr.flush()?;
                        }
                        Event::Reasoning(text) => {
                            if let Some(turn) = session.turns.last_mut() { turn.reasoning.push_str(&text); }
                            if show_reasoning { stderr.write_all(terminal_text(&text).as_bytes())?; stderr.flush()?; }
                        }
                        Event::Reset => {
                            if let Some(turn) = session.turns.last_mut() { turn.content.clear(); turn.reasoning.clear(); }
                        }
                        Event::History(history) => { session.history = history; session.save()?; }
                        Event::Context(info) => {writeln!(stderr,"{}",info.line())?;}
                        Event::Usage {usage,finished:true,complete,..} => {writeln!(stderr,"\n实际usage：{}{}",usage.line(),if complete {""}else{"（未报告或不完整）"})?;}
                        Event::Phase(label) => { writeln!(stderr,"阶段：{label}")?; }
                        Event::Status(text) => { writeln!(stderr, "{text}")?; }
                        Event::Approval { token, tool, target, preview } => {
                            let preview = terminal_text(&preview);
                            writeln!(stderr, "\n════ 等待人工确认：{} ════\n目标：{}\n状态：尚未执行\n\n{preview}\n\ny + Enter：批准一次；Enter / n + Enter：拒绝 [y/N]",terminal_text(&tool),terminal_text(&target))?; stderr.flush()?;
                            if io::stdin().is_terminal() {
                                enable_raw_mode()?; raw.0 = true;
                                approval = Some(ApprovalInput { token, input: String::new() });
                            } else {
                                writeln!(stderr, "非交互输入：默认拒绝执行")?;
                                let _ = control_tx.send(Control::Approve { token, allow: false });
                            }
                        }
                        Event::ApprovalClosed => {
                            approval = None;
                            if raw.0 { disable_raw_mode()?; raw.0 = false; }
                        }
                        _ => {}
                    }
                },
                _ = tokio::time::sleep(Duration::from_millis(16)), if approval.is_some() => {
                    if event::poll(Duration::ZERO)? {
                        if let TerminalEvent::Key(key) = event::read()? {
                            let pending = approval.as_mut().unwrap();
                            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') || key.code == KeyCode::Esc {
                                let _ = control_tx.send(Control::Cancel);
                                approval = None;
                                disable_raw_mode()?; raw.0 = false;
                            } else {
                                match key.code {
                                    KeyCode::Char(ch) => { pending.input.push(ch); }
                                    KeyCode::Backspace => { pending.input.pop(); }
                                    KeyCode::Enter => {
                                        let allow = pending.input.trim().eq_ignore_ascii_case("y");
                                        let _ = control_tx.send(Control::Approve { token: pending.token, allow });
                                        approval = None;
                                        disable_raw_mode()?; raw.0 = false;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }.await;
    if result.is_err() {
        let _ = control_tx.send(Control::Cancel);
        worker.abort();
    }
    result
}
