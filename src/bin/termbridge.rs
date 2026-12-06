//! termbridge —— 人类管理员 CLI
//!
//! 与 `termbridge-mcp`（AI Agent MCP server）互补，提供交互式终端供管理员直接操作。
//! 命令：hosts / connect / sessions / attach / detach
//!
//! 交互式终端（connect/attach）流程：
//! 1. SessionManager.open_session / attach_remote_session → 拿到本地 session_id
//! 2. prepare_for_raw_mode → 中止 Session 内部 read_task（否则会与 read_raw 竞争 handle.read）
//! 3. crossterm enable_raw_mode → 终端进入 raw mode
//! 4. 事件线程：crossterm poll+read 同时处理键盘输入和窗口 resize
//!    - 键盘 → key_event_to_bytes → write_raw → 远端 PTY
//!    - resize → resize → 远端 PTY window_change
//! 5. 主循环：read_raw → stdout（PTY 输出实时显示）
//! 6. 退出（PTY EOF / 错误）：停事件线程 → disable_raw_mode → close/detach

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use termbridge::application::host_policy::{default_config_path, HostPolicyResolver};
use termbridge::application::hosts::HostManager;
use termbridge::application::sessions::SessionManager;
use termbridge::domain::credential::{CredentialProvider, NoopCredentialProvider};
use termbridge::domain::provider::{PtySize, TerminalProvider};
use termbridge::infrastructure::credential::HelperCredentialProvider;
use termbridge::infrastructure::persistent::PersistentProvider;
use termbridge::transport::mcp::server::EMBEDDED_SKILL_MD;

// ───────────────────────────────────────────────────────────────────────────
// CLI 定义
// ───────────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "termbridge", version, about = "TermBridge CLI — 人类管理员工具")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 列出 ~/.ssh/config 中已配置的主机
    Hosts,
    /// 显示 host policy（ADR-0017：hosts.toml 中的 per-host 策略）
    Policy {
        /// 可选：只显示某个 host 的策略（省略则显示全部已配置 host）
        host: Option<String>,
    },
    /// 连接到主机（开新 persistent session，进入交互式终端）
    Connect {
        /// SSH config 中的 Host 别名
        host: String,
    },
    /// 列出远端 daemon 上的 persistent session
    Sessions {
        /// SSH config 中的 Host 别名
        host: String,
    },
    /// attach 到远端已有 session（进入交互式终端，退出时 detach 保留远端 session）
    Attach {
        /// SSH config 中的 Host 别名
        host: String,
        /// 远端 session ID（可用 sessions 命令查看）
        session_id: String,
    },
    /// detach 命令（交互式终端退出时自动处理，此命令暂不支持独立 detach）
    Detach {
        /// 本地 session ID
        session_id: String,
    },
    /// 管理运行中的 MCP server instance（ADR-0018）：`termbridge mcp list`
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// 管理 MCP server 上的 session（ADR-0018）：`termbridge session list|approve`
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// 安装、查看或导出内置 Agent Skill（SKILL.md）
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// 一键诊断本机 TermBridge 环境（二进制/SSH/凭据/agentd/hosts.toml/IPC/SKILL.md/版本）
    Doctor,
    /// 检查是否有新版本并输出当前安装方式对应的升级命令
    Update {
        /// 仅检查版本状态：发现新版本时以非零退出码返回（便于脚本检测）
        #[arg(long)]
        check: bool,
    },
    /// 向后兼容别名：`termbridge mcp-list`（请使用 `termbridge mcp list`）
    #[command(hide = true)]
    McpList,
    /// 向后兼容别名：`termbridge session-list`（请使用 `termbridge session list`）
    #[command(hide = true)]
    SessionList {
        /// 可选：指定 MCP instance ID（默认连第一个）
        #[arg(long)]
        instance: Option<String>,
    },
    /// 向后兼容别名：`termbridge session-approve`（请使用 `termbridge session approve`）
    #[command(hide = true)]
    SessionApprove {
        /// session ID
        session_id: String,
        /// 可选：指定 MCP instance ID
        #[arg(long)]
        instance: Option<String>,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// 列出运行中的 MCP server instance
    List,
}

#[derive(Subcommand)]
enum SessionAction {
    /// 列出 MCP server 上的 session
    List {
        /// 可选：指定 MCP instance ID（默认连第一个）
        #[arg(long)]
        instance: Option<String>,
    },
    /// 批准 session 进入 unrestricted 模式（或切回 standard）
    Approve {
        /// session ID
        session_id: String,
        /// 目标模式：unrestricted（默认）或 standard
        #[arg(long, default_value = "unrestricted")]
        mode: String,
        /// 可选：指定 MCP instance ID（默认连第一个）
        #[arg(long)]
        instance: Option<String>,
    },
}

#[derive(Subcommand)]
enum SkillAction {
    /// 一键安装或更新内置 SKILL.md 到 AI 客户端目录（自动探测已安装客户端）
    Install {
        /// 目标客户端：claude | codex | cursor | trae | opencode | agents | gemini | all（省略则自动探测）
        #[arg(long)]
        client: Option<String>,
        /// 安装到当前项目目录（如 ./.claude/skills/termbridge/SKILL.md、./.trae/skills/...）
        #[arg(long)]
        project: bool,
        /// 自定义目标目录或文件路径（与 --client 互斥）
        #[arg(long, conflicts_with = "client")]
        dir: Option<PathBuf>,
    },
    /// 检查各 AI 客户端目录中已安装的 SKILL.md 与当前二进制版本是否一致
    Status,
    /// 将当前二进制内嵌的 SKILL.md 原样输出到 stdout
    Print,
}

#[tokio::main]
async fn main() -> Result<()> {
    // 先解析 CLI 参数，避免 --version / --help 触发更新检查与写缓存
    let cli = Cli::parse();
    // 短命 CLI 只读已有缓存提示更新，不 spawn 会被瞬间杀掉的后台线程，避免浪费退避窗口；
    // `skill print`（管道输出）与自带在线检查的 `doctor` / `update` 跳过缓存提示。
    if !matches!(
        cli.command,
        Command::Skill {
            action: SkillAction::Print
        } | Command::Doctor
            | Command::Update { .. }
    ) {
        termbridge::infrastructure::update_check::check_for_updates_cached_only();
    }

    match cli.command {
        Command::Hosts => cmd_hosts(),
        Command::Policy { host } => cmd_policy(host.as_deref()),
        Command::Connect { host } => cmd_connect(&host).await,
        Command::Sessions { host } => cmd_sessions(&host).await,
        Command::Attach { host, session_id } => cmd_attach(&host, &session_id).await,
        Command::Detach { session_id } => cmd_detach(&session_id),
        Command::Mcp { action } => match action {
            McpAction::List => cmd_mcp_list(),
        },
        Command::Session { action } => match action {
            SessionAction::List { instance } => cmd_session_list(instance.as_deref()).await,
            SessionAction::Approve {
                session_id,
                mode,
                instance,
            } => cmd_session_approve(&session_id, &mode, instance.as_deref()).await,
        },
        Command::Skill { action } => match action {
            SkillAction::Install {
                client,
                project,
                dir,
            } => cmd_skill_install(client.as_deref(), project, dir.as_deref()),
            SkillAction::Status => cmd_skill_status(),
            SkillAction::Print => {
                print!("{EMBEDDED_SKILL_MD}");
                Ok(())
            }
        },
        Command::Doctor => cmd_doctor(),
        Command::Update { check } => cmd_update(check),
        Command::McpList => cmd_mcp_list(),
        Command::SessionList { instance } => cmd_session_list(instance.as_deref()).await,
        Command::SessionApprove { session_id, instance } => {
            cmd_session_approve(&session_id, "unrestricted", instance.as_deref()).await
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// hosts
// ───────────────────────────────────────────────────────────────────────────

fn cmd_hosts() -> Result<()> {
    let mgr = HostManager::new();
    let hosts = mgr.list_hosts();
    if hosts.is_empty() {
        println!("(no hosts in ~/.ssh/config)");
        return Ok(());
    }
    println!("{:<20} {}", "NAME", "HOSTNAME");
    for h in hosts {
        println!(
            "{:<20} {}",
            h.alias,
            h.hostname.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// policy（ADR-0017 §4 第 6 步：展示 host policy）
// ───────────────────────────────────────────────────────────────────────────

/// 显示 hosts.toml 中的 host policy（ADR-0017）。
///
/// - `termbridge policy`：列出全部已配置 host 的**有效策略**（host policy > system default）
/// - `termbridge policy <host>`：单 host 视图——已配置值 + 有效值 + 修改提示
///
/// 只读展示，不修改配置（ADR-0017 §2.2 不可变原则）。配置文件由用户手动编辑。
fn cmd_policy(host: Option<&str>) -> Result<()> {
    let resolver = HostPolicyResolver::load_default();
    let path = default_config_path();

    match host {
        // 单 host 视图：已配置值（可能有省略）+ 有效值（已合并优先级）
        Some(alias) => {
            println!("host: {alias}");
            println!("config: {}", path.display());
            match resolver.get_host_policy(alias) {
                Some(policy) => {
                    let auth = policy
                        .auth
                        .map(|a| a.to_string())
                        .unwrap_or_else(|| "-".into());
                    let session = policy
                        .session
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "-".into());
                    println!("configured: auth = {auth}, session = {session} (- = 省略，走 system default)");
                }
                None => {
                    println!("configured: (none — 未在 hosts.toml 配置，走 system default)");
                }
            }
            let effective = resolver.resolve(alias, None, None);
            println!("effective: auth = {}, session = {}", effective.auth, effective.session);
            println!("hint: edit {} to change this host's policy", path.display());
        }
        // 全部视图：已配置 host 的有效策略表
        None => {
            println!("config: {}", path.display());
            let mut hosts = resolver.list_configured_hosts();
            if hosts.is_empty() {
                println!("(no hosts.toml — all hosts use system defaults: auth = auto, session = standard)");
                println!(
                    "hint: create {} to configure per-host policies: [hosts.<alias>] auth = \"key\" | \"password\" | \"auto\", session = \"standard\" | \"persistent\" (IP 类别名必须加引号: [hosts.\"192.168.1.180\"])",
                    path.display()
                );
                return Ok(());
            }
            hosts.sort_unstable();
            println!("{:<20} {:<10} {:<10}", "HOST", "AUTH", "SESSION");
            for alias in hosts {
                let p = resolver.resolve(&alias, None, None);
                println!("{:<20} {:<10} {:<10}", alias, p.auth, p.session);
            }
            println!("hint: hosts not listed above use system defaults (auth = auto, session = standard)");
        }
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// sessions
// ───────────────────────────────────────────────────────────────────────────

/// 构建 CLI 用 SessionManager：接入 HostPolicyResolver + HelperCredentialProvider（若可用），
/// 让 `termbridge connect` 同样支持 `hosts.toml` 与 `auth = "password"` 主机。
fn build_cli_session_manager() -> SessionManager {
    let provider = Arc::new(PersistentProvider::default()) as Arc<dyn TerminalProvider>;
    let host_policy = HostPolicyResolver::load_default();
    let credential_provider: Arc<dyn CredentialProvider> =
        match HelperCredentialProvider::new() {
            Ok(h) => Arc::new(h),
            Err(_) => Arc::new(NoopCredentialProvider),
        };
    SessionManager::with_host_policy(provider, host_policy, credential_provider)
}

async fn cmd_sessions(host: &str) -> Result<()> {
    let mgr = build_cli_session_manager();
    let sessions = mgr
        .list_remote_sessions(&host.to_string())
        .await
        .context("list_remote_sessions failed")?;
    if sessions.is_empty() {
        println!("(no remote sessions)");
        return Ok(());
    }
    println!("{:<10} {:<20} {:<10}", "ID", "NAME", "STATE");
    for s in sessions {
        let id_short: String = s.id.chars().take(8).collect();
        println!(
            "{:<10} {:<20} {:<10}",
            id_short,
            s.name.as_deref().unwrap_or("-"),
            s.state
        );
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// connect
// ───────────────────────────────────────────────────────────────────────────

async fn cmd_connect(host: &str) -> Result<()> {
    let mgr = Arc::new(build_cli_session_manager());

    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 遵循 hosts.toml 策略（对 auth=password 主机不强行要求 persistent）
    let session_id = mgr
        .open_session(
            &host.to_string(),
            Some(PtySize { rows, cols }),
            None,
            Some(format!("cli-{ts}")),
        )
        .await
        .context("open_session failed")?;

    let id_short: String = session_id.chars().take(8).collect();
    println!("Connected to {host} (session: {id_short})");

    let result = interactive_terminal(Arc::clone(&mgr), &session_id).await;

    // connect 退出时 close（新 session，用户拥有生命周期）
    let _ = mgr.close_session(&session_id).await;
    if result.is_ok() {
        println!("\nDisconnected.");
    }
    result
}

// ───────────────────────────────────────────────────────────────────────────
// attach
// ───────────────────────────────────────────────────────────────────────────

async fn cmd_attach(host: &str, remote_session_id: &str) -> Result<()> {
    let mgr = Arc::new(build_cli_session_manager());

    let session_id = mgr
        .attach_remote_session(
            &host.to_string(),
            remote_session_id,
            Some("cli-reattach".to_string()),
        )
        .await
        .context("attach_remote_session failed")?;

    let id_short: String = session_id.chars().take(8).collect();
    println!("Attached to {remote_session_id} (local session: {id_short})");

    let result = interactive_terminal(Arc::clone(&mgr), &session_id).await;

    // attach 退出时 detach（保留远端 session 供后续 re-attach）
    let _ = mgr.detach_session(&session_id).await;
    if result.is_ok() {
        println!("\nDisconnected (remote session preserved).");
    }
    result
}

// ───────────────────────────────────────────────────────────────────────────
// detach
// ───────────────────────────────────────────────────────────────────────────

fn cmd_detach(_session_id: &str) -> Result<()> {
    // CLI 脚本模式不支持独立 detach（本地 session 不跨进程存活）。
    // 交互式终端内关闭终端窗口或 Ctrl+D 退出远端 shell 即可断开。
    println!("detach is only available in interactive mode.");
    println!("  connect 退出时自动 close 远端 session。");
    println!("  attach 退出时自动 detach 保留远端 session。");
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// 交互式终端（connect/attach 共用）
// ───────────────────────────────────────────────────────────────────────────

async fn interactive_terminal(
    mgr: Arc<SessionManager>,
    session_id: &str,
) -> Result<()> {
    // 1. 中止 Session 内部 read_task，让 read_raw 独占 handle.read()
    //    （否则 read_task 和 read_raw 都是单消费者，会交替拿到数据导致输出丢失）
    mgr.prepare_for_raw_mode(session_id)
        .context("prepare_for_raw_mode failed")?;

    // 2. 进入 raw mode（RAII Drop 守卫：异常/panic/早退路径必定恢复终端状态）
    struct RawModeGuard;
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            crossterm::terminal::disable_raw_mode().ok();
        }
    }
    crossterm::terminal::enable_raw_mode().context("enable_raw_mode failed")?;
    let _raw_guard = RawModeGuard;

    // 3. 同步当前终端尺寸到远端 PTY
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let _ = mgr.resize(session_id, cols, rows).await;

    // 4. 创建 input/resize 事件 channel
    let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(64);
    let (resize_tx, mut resize_rx) = mpsc::channel::<(u16, u16)>(16);
    let running = Arc::new(AtomicBool::new(true));

    // 5. spawn 事件读取线程（blocking: crossterm poll + read）
    let running_clone = Arc::clone(&running);
    let event_thread = std::thread::spawn(move || {
        while running_clone.load(Ordering::Relaxed) {
            match crossterm::event::poll(std::time::Duration::from_millis(100)) {
                Ok(true) => match crossterm::event::read() {
                    Ok(crossterm::event::Event::Key(key)) => {
                        use crossterm::event::KeyEventKind;
                        if matches!(
                            key.kind,
                            KeyEventKind::Press | KeyEventKind::Repeat
                        ) {
                            if let Some(bytes) = key_event_to_bytes(key) {
                                if input_tx.blocking_send(bytes).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(crossterm::event::Event::Resize(cols, rows)) => {
                        let _ = resize_tx.blocking_send((cols, rows));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    // 6. spawn write task: 键盘输入 → write_raw → 远端 PTY
    let mgr_write = Arc::clone(&mgr);
    let sid_write = session_id.to_string();
    let mut write_task = tokio::spawn(async move {
        while let Some(bytes) = input_rx.recv().await {
            if let Err(e) = mgr_write.write_raw(&sid_write, &bytes).await {
                eprint!("write_raw error: {e}\r\n");
                break;
            }
        }
    });

    // 7. spawn resize task: resize 事件 → resize → 远端 PTY
    let mgr_resize = Arc::clone(&mgr);
    let sid_resize = session_id.to_string();
    let resize_task = tokio::spawn(async move {
        while let Some((cols, rows)) = resize_rx.recv().await {
            if let Err(e) = mgr_resize.resize(&sid_resize, cols, rows).await {
                eprint!("resize error: {e}\r\n");
            }
        }
    });

    // 8. 主循环: read_raw → stdout（PTY 输出实时显示）
    //    用 select! 同时等 PTY 输出和 write_task 结束
    //    write_task 结束（stdin EOF / 事件线程退出）→ 发 Ctrl+D 给远端 shell → 等 PTY EOF
    let mut stdout = tokio::io::stdout();
    let main_result = loop {
        tokio::select! {
            // PTY → stdout
            read_res = mgr.read_raw(session_id) => {
                match read_res {
                    Ok(Some(data)) => {
                        if let Err(e) = stdout.write_all(&data).await {
                            break Err(anyhow::anyhow!("stdout write error: {e}"));
                        }
                        if let Err(e) = stdout.flush().await {
                            break Err(anyhow::anyhow!("stdout flush error: {e}"));
                        }
                    }
                    Ok(None) => break Ok(()), // PTY EOF（远端 shell 退出 / 连接断开）
                    Err(e) => break Err(anyhow::anyhow!("read_raw error: {e}")),
                }
            }
            // write_task 结束 → stdin EOF，发 Ctrl+D 让远端 shell 退出
            _ = &mut write_task => {
                // 发 Ctrl+D 触发远端 shell 退出（空行 EOF）
                let _ = mgr.send_control(session_id, termbridge::domain::provider::ControlKey::CtrlD).await;
                // 继续读 PTY 直到 EOF（shell 退出后的最后输出）
                loop {
                    match mgr.read_raw(session_id).await {
                        Ok(Some(data)) => {
                            let _ = stdout.write_all(&data).await;
                            let _ = stdout.flush().await;
                        }
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                break Ok(());
            }
        }
    };

    // 9. 清理：停事件线程 → 禁用 raw mode → abort resize task
    running.store(false, Ordering::Relaxed);
    let _ = event_thread.join(); // 等待事件线程退出（最多 100ms）
    crossterm::terminal::disable_raw_mode().ok();
    resize_task.abort();

    main_result
}

// ───────────────────────────────────────────────────────────────────────────
// 键盘事件 → PTY 字节序列
// ───────────────────────────────────────────────────────────────────────────

/// 将 crossterm KeyEvent 转为 PTY 字节序列。
///
/// 处理：
/// - Ctrl+letter → 0x01-0x1a（终端控制字符，如 Ctrl+C=0x03, Ctrl+D=0x04）
/// - Alt+key → ESC + key（Emacs 风格 Meta 键）
/// - 普通字符 → UTF-8
/// - 方向键 / Home / End / PageUp / PageDown / Delete / Insert → ANSI escape 序列
fn key_event_to_bytes(key: crossterm::event::KeyEvent) -> Option<Vec<u8>> {
    use crossterm::event::{KeyCode, KeyModifiers};

    let code = key.code;
    let mods = key.modifiers;

    // Windows AltGr 会上报 CONTROL | ALT + 可打印符号（如 @ { } [ ] \ | ~），
    // 不能加 ESC 前缀也不能转控制字符（W6）
    if mods.contains(KeyModifiers::CONTROL) && mods.contains(KeyModifiers::ALT) {
        if let KeyCode::Char(c) = code {
            if !c.is_ascii_alphabetic() {
                return Some(c.to_string().into_bytes());
            }
        }
    }

    // Ctrl+letter / Ctrl+符号 → 0x00-0x1f
    if mods.contains(KeyModifiers::CONTROL) {
        if let KeyCode::Char(c) = code {
            let lower = c.to_ascii_lowercase();
            let ctrl_byte = match lower {
                'a'..='z' => Some((lower as u8) - b'a' + 1),
                '@' | ' ' => Some(0x00),
                '[' => Some(0x1b),
                '\\' => Some(0x1c),
                ']' => Some(0x1d),
                '^' | '6' => Some(0x1e),
                '_' | '/' => Some(0x1f),
                _ => None,
            };
            if let Some(b) = ctrl_byte {
                return Some(vec![b]);
            }
        }
    }

    // Alt+key → ESC + key bytes
    if mods.contains(KeyModifiers::ALT) {
        if let Some(mut bytes) = key_code_to_bytes(code) {
            let mut result = vec![0x1b];
            result.append(&mut bytes);
            return Some(result);
        }
    }

    // 普通键
    key_code_to_bytes(code)
}

fn key_code_to_bytes(code: crossterm::event::KeyCode) -> Option<Vec<u8>> {
    use crossterm::event::KeyCode;
    match code {
        KeyCode::Char(c) => Some(c.to_string().into_bytes()),
        KeyCode::Enter => Some(b"\r".to_vec()),
        KeyCode::Tab => Some(b"\t".to_vec()),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => Some(b"\x7f".to_vec()),
        KeyCode::Esc => Some(b"\x1b".to_vec()),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        KeyCode::Home => Some(b"\x1b[H".to_vec()),
        KeyCode::End => Some(b"\x1b[F".to_vec()),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::Insert => Some(b"\x1b[2~".to_vec()),
        KeyCode::F(1) => Some(b"\x1bOP".to_vec()),
        KeyCode::F(2) => Some(b"\x1bOQ".to_vec()),
        KeyCode::F(3) => Some(b"\x1bOR".to_vec()),
        KeyCode::F(4) => Some(b"\x1bOS".to_vec()),
        KeyCode::F(5) => Some(b"\x1b[15~".to_vec()),
        KeyCode::F(6) => Some(b"\x1b[17~".to_vec()),
        KeyCode::F(7) => Some(b"\x1b[18~".to_vec()),
        KeyCode::F(8) => Some(b"\x1b[19~".to_vec()),
        KeyCode::F(9) => Some(b"\x1b[20~".to_vec()),
        KeyCode::F(10) => Some(b"\x1b[21~".to_vec()),
        KeyCode::F(11) => Some(b"\x1b[23~".to_vec()),
        KeyCode::F(12) => Some(b"\x1b[24~".to_vec()),
        _ => None,
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Control IPC 客户端（ADR-0018）
// ───────────────────────────────────────────────────────────────────────────

/// 连接到 MCP server 的 Control IPC，发送 HELLO + 请求。
///
/// 流程：发现 instance → 连接 endpoint → HELLO token → 发请求 → 读响应
async fn control_ipc_call(
    instance_id: Option<&str>,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // 1. 发现 instance
    let instances = termbridge::transport::control::InstanceRegistry::list_instances();
    if instances.is_empty() {
        anyhow::bail!(
            "no running TermBridge MCP server found.\n\
             Start one first (e.g. via your MCP client), then retry."
        );
    }

    // 选择 instance：指定 ID（按 endpoint 子串匹配）或取第一个
    let info = if let Some(id) = instance_id {
        instances
            .iter()
            .find(|i| i.endpoint.contains(id))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "instance '{}' not found among {} running instances",
                    id,
                    instances.len()
                )
            })?
    } else {
        if instances.len() > 1 {
            eprintln!(
                "[提示] 发现 {} 个运行中的 MCP server，使用第一个。用 --instance 指定。",
                instances.len()
            );
        }
        &instances[0]
    };

    // 2. 连接 endpoint（用 Box<dyn AsyncRead/AsyncWrite> 抽象平台差异）
    let (reader, mut writer): (
        Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
    ) = connect_endpoint_split(&info.endpoint).await?;

    const IPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    // 3. HELLO token 认证
    let hello = serde_json::json!({"token": &info.token});
    tokio::time::timeout(IPC_TIMEOUT, async {
        writer.write_all(format!("{hello}\n").as_bytes()).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("control IPC HELLO write timed out"))??;

    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    tokio::time::timeout(IPC_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| anyhow::anyhow!("control IPC HELLO read timed out"))??;
    let hello_resp: serde_json::Value = serde_json::from_str(line.trim())?;
    if hello_resp.get("ok") != Some(&serde_json::Value::Bool(true)) {
        anyhow::bail!("HELLO authentication failed: {}", hello_resp);
    }

    // 4. 发请求
    line.clear();
    let req = serde_json::json!({"id": 1, "method": method, "params": params});
    tokio::time::timeout(IPC_TIMEOUT, async {
        writer.write_all(format!("{req}\n").as_bytes()).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| anyhow::anyhow!("control IPC request write timed out"))??;
    tokio::time::timeout(IPC_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| anyhow::anyhow!("control IPC response read timed out"))??;
    let resp: serde_json::Value = serde_json::from_str(line.trim())?;
    if resp.get("ok") == Some(&serde_json::Value::Bool(true)) {
        Ok(resp["result"].clone())
    } else {
        let err = &resp["error"];
        anyhow::bail!(
            "control IPC error: {} - {}",
            err["code"].as_str().unwrap_or("?"),
            err["message"].as_str().unwrap_or("?")
        )
    }
}

/// 连接到 endpoint，返回分离的 reader/writer（平台抽象）。
///
/// - Linux/macOS：endpoint 以 `/` 开头时走 Unix socket
/// - Windows：endpoint 形如 `\\.\pipe\...`，走 Named Pipe 客户端（ADR-0018
///   修订后 Windows 传输层为带 DACL 的 Named Pipe）
async fn connect_endpoint_split(
    endpoint: &str,
) -> Result<(
    Box<dyn tokio::io::AsyncRead + Unpin + Send>,
    Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
)> {
    // Windows：Named Pipe 客户端
    #[cfg(target_os = "windows")]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        // ERROR_PIPE_BUSY：所有 pipe 实例都被占用（server accept loop 正在
        // 补建下一实例）。标准做法：短暂等待后重试，有界防止死循环。
        const PIPE_BUSY_RETRY_MS: u64 = 50;
        const PIPE_BUSY_MAX_WAIT_MS: u64 = 2000;

        let mut waited = 0u64;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(stream) => {
                    let (r, w) = tokio::io::split(stream);
                    return Ok((Box::new(r), Box::new(w)));
                }
                Err(e) if e.raw_os_error() == Some(231) => {
                    // ERROR_PIPE_BUSY
                    if waited >= PIPE_BUSY_MAX_WAIT_MS {
                        anyhow::bail!(
                            "connect to pipe {} failed: busy after {}ms: {}",
                            endpoint,
                            waited,
                            e
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(PIPE_BUSY_RETRY_MS))
                        .await;
                    waited += PIPE_BUSY_RETRY_MS;
                }
                Err(e) => {
                    anyhow::bail!("connect to {} failed: {}", endpoint, e);
                }
            }
        }
    }

    // Unix：Unix socket（各 cfg 块为函数尾表达式：Windows 上 loop 永不退出，
    // Unix/其他平台以 Ok(...) 收尾，保证所有平台类型正确）
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if endpoint.starts_with('/') {
            let stream = tokio::net::UnixStream::connect(endpoint)
                .await
                .map_err(|e| anyhow::anyhow!("connect Unix socket {} failed: {}", endpoint, e))?;
            let (r, w) = tokio::io::split(stream);
            Ok((Box::new(r), Box::new(w)))
        } else {
            // 兼容旧 instance 文件记录的 tcp:// 端点（ADR-0018 修订前的残留）
            let addr = endpoint.strip_prefix("tcp://").unwrap_or(endpoint);
            let stream = tokio::net::TcpStream::connect(addr)
                .await
                .map_err(|e| anyhow::anyhow!("connect to {} failed: {}", endpoint, e))?;
            let (r, w) = tokio::io::split(stream);
            Ok((Box::new(r), Box::new(w)))
        }
    }

    // 其他平台（无 Named Pipe 也无 Unix socket 支持）
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let addr = endpoint.strip_prefix("tcp://").unwrap_or(endpoint);
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| anyhow::anyhow!("connect to {} failed: {}", endpoint, e))?;
        let (r, w) = tokio::io::split(stream);
        Ok((Box::new(r), Box::new(w)))
    }
}

/// termbridge mcp list —— 列出运行中的 MCP server instance
fn cmd_mcp_list() -> Result<()> {
    let instances = termbridge::transport::control::InstanceRegistry::list_instances();
    if instances.is_empty() {
        println!("(no running TermBridge MCP server)");
        println!("hint: start an MCP client (Claude / Codex / OpenCode) to launch termbridge-mcp");
        return Ok(());
    }
    println!(
        "{:<20} {:<8} {:<15} {:<20}",
        "INSTANCE", "PID", "TRANSPORT", "ENDPOINT"
    );
    println!("{:-<70}", "");
    for i in &instances {
        // 剥离 "termbridge-mcp-" / "mcp-" 前缀和 ".sock" 后缀，提取唯一 <pid>-<rand>
        //（修复 Windows 上所有管道名均截断成 "termbrid" 导致 --instance 不可用的问题，W6）
        let raw_seg = i
            .endpoint
            .rsplit(|c| c == '/' || c == '\\')
            .next()
            .unwrap_or(&i.endpoint);
        let cleaned = raw_seg
            .strip_prefix("termbridge-mcp-")
            .or_else(|| raw_seg.strip_prefix("mcp-"))
            .unwrap_or(raw_seg)
            .strip_suffix(".sock")
            .unwrap_or(raw_seg);
        let id_short: String = cleaned.chars().take(18).collect();
        println!(
            "{:<20} {:<8} {:<15} {:<20}",
            id_short, i.pid, i.transport, i.endpoint
        );
    }
    Ok(())
}

/// termbridge session list —— 列出 MCP server 上的 session
async fn cmd_session_list(instance: Option<&str>) -> Result<()> {
    let result = control_ipc_call(instance, "session.list", serde_json::json!({})).await?;
    let sessions = result
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("unexpected response: not an array"))?;
    if sessions.is_empty() {
        println!("(no sessions)");
        return Ok(());
    }
    println!(
        "{:<20} {:<20} {:<10} {:<15}",
        "ID", "HOST", "STATE", "APPROVAL"
    );
    println!("{:-<70}", "");
    for s in sessions {
        let id = s["id"].as_str().unwrap_or("?");
        let id_short: String = id.chars().take(20).collect();
        println!(
            "{:<20} {:<20} {:<10} {:<15}",
            id_short,
            s["host"].as_str().unwrap_or("-"),
            s["state"].as_str().unwrap_or("?"),
            s["approval_mode"].as_str().unwrap_or("?"),
        );
    }
    Ok(())
}

/// termbridge session approve <session_id> —— 批准 session 进入 unrestricted（或恢复 standard）模式
async fn cmd_session_approve(session_id: &str, mode: &str, instance: Option<&str>) -> Result<()> {
    let result = control_ipc_call(
        instance,
        "session.set_approval_mode",
        serde_json::json!({"session_id": session_id, "mode": mode}),
    )
    .await?;
    let applied = result["approval_mode"].as_str().unwrap_or("?");
    println!("✓ session {} approval mode set to: {}", session_id, applied);
    if applied == "unrestricted" {
        println!("  Confirm guardrails (sudo, rm -rf /tmp, etc.) are skipped for this session.");
        println!("  Hard-deny rules (rm -rf /, mkfs, dd of=/dev/) and SSH/path safety remain enforced.");
        println!("  Approval resets when the session closes.");
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// skill（内置 SKILL.md 一键安装 / 版本检测 / 导出）
// ───────────────────────────────────────────────────────────────────────────

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 从 SKILL.md frontmatter 提取 `metadata.version`。
fn parse_skill_version(content: &str) -> Option<String> {
    let mut in_meta = false;
    for line in content.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end == "metadata:" {
            in_meta = true;
            continue;
        }
        if in_meta {
            if !line.starts_with(' ') && !line.starts_with('\t') {
                break;
            }
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("version:") {
                let v = rest.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

struct SkillTarget {
    label: &'static str,
    detect_root: PathBuf,
    skill_path: PathBuf,
}

fn known_skill_targets(project: bool) -> Result<Vec<SkillTarget>> {
    if project {
        let cwd = std::env::current_dir().context("cannot determine current directory")?;
        return Ok(vec![
            SkillTarget {
                label: "claude (project)",
                detect_root: cwd.join(".claude"),
                skill_path: cwd.join(".claude/skills/termbridge/SKILL.md"),
            },
            SkillTarget {
                label: "trae (project)",
                detect_root: cwd.join(".trae"),
                skill_path: cwd.join(".trae/skills/termbridge/SKILL.md"),
            },
            SkillTarget {
                label: "codex (project)",
                detect_root: cwd.join(".codex"),
                skill_path: cwd.join(".codex/skills/termbridge/SKILL.md"),
            },
            SkillTarget {
                label: "cursor (project)",
                detect_root: cwd.join(".cursor"),
                skill_path: cwd.join(".cursor/skills/termbridge/SKILL.md"),
            },
            SkillTarget {
                label: "agents (project)",
                detect_root: cwd.join(".agents"),
                skill_path: cwd.join(".agents/skills/termbridge/SKILL.md"),
            },
            SkillTarget {
                label: "opencode (project)",
                detect_root: cwd.join(".opencode"),
                skill_path: cwd.join(".opencode/skills/termbridge/SKILL.md"),
            },
        ]);
    }

    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
    let opencode_root = if cfg!(windows) {
        dirs::config_dir()
            .unwrap_or_else(|| home.join(".config"))
            .join("opencode")
    } else {
        home.join(".config/opencode")
    };

    let mut targets = vec![
        SkillTarget {
            label: "claude",
            detect_root: home.join(".claude"),
            skill_path: home.join(".claude/skills/termbridge/SKILL.md"),
        },
        SkillTarget {
            label: "codex",
            detect_root: home.join(".codex"),
            skill_path: home.join(".codex/skills/termbridge/SKILL.md"),
        },
        SkillTarget {
            label: "agents",
            detect_root: home.join(".agents"),
            skill_path: home.join(".agents/skills/termbridge/SKILL.md"),
        },
        SkillTarget {
            label: "cursor",
            detect_root: home.join(".cursor"),
            skill_path: home.join(".cursor/skills/termbridge/SKILL.md"),
        },
        SkillTarget {
            label: "opencode",
            detect_root: opencode_root.clone(),
            skill_path: opencode_root.join("skills/termbridge/SKILL.md"),
        },
        SkillTarget {
            label: "trae",
            detect_root: home.join(".trae"),
            skill_path: home.join(".trae/skills/termbridge/SKILL.md"),
        },
        SkillTarget {
            label: "gemini",
            detect_root: home.join(".gemini/config"),
            skill_path: home.join(".gemini/config/skills/termbridge/SKILL.md"),
        },
    ];
    if let Ok(cwd) = std::env::current_dir() {
        let project_trae = cwd.join(".trae");
        if project_trae.is_dir() {
            targets.push(SkillTarget {
                label: "trae (project)",
                detect_root: project_trae.clone(),
                skill_path: project_trae.join("skills/termbridge/SKILL.md"),
            });
        }
    }
    Ok(targets)
}

fn write_skill_atomic(dest: &Path) -> Result<String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let existing = std::fs::read_to_string(dest).ok();
    if existing.as_deref() == Some(EMBEDDED_SKILL_MD) {
        return Ok(format!("up to date (v{CURRENT_VERSION})"));
    }
    let status = match existing.as_deref().and_then(parse_skill_version) {
        Some(old) if old != CURRENT_VERSION => format!("updated v{old} -> v{CURRENT_VERSION}"),
        Some(_) => format!("refreshed (v{CURRENT_VERSION})"),
        None => format!("installed (v{CURRENT_VERSION})"),
    };

    let tmp = dest.with_file_name(format!(".SKILL.md.tmp-{}", std::process::id()));
    std::fs::write(&tmp, EMBEDDED_SKILL_MD)
        .with_context(|| format!("failed to write temporary file {}", tmp.display()))?;
    if std::fs::rename(&tmp, dest).is_err() {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(dest, EMBEDDED_SKILL_MD)
            .with_context(|| format!("failed to write {}", dest.display()))?;
    }
    Ok(status)
}

fn cmd_skill_install(
    client: Option<&str>,
    project: bool,
    custom_dir: Option<&Path>,
) -> Result<()> {
    if let Some(dir) = custom_dir {
        let dest = if dir
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            dir.to_path_buf()
        } else {
            dir.join("SKILL.md")
        };
        let status = write_skill_atomic(&dest)?;
        println!("✓ [custom] {} — {}", dest.display(), status);
        return Ok(());
    }

    let targets = known_skill_targets(project)?;
    let selected: Vec<&SkillTarget> = match client {
        Some(c) if c.eq_ignore_ascii_case("all") => targets.iter().collect(),
        Some(c) => {
            let needle = c.to_ascii_lowercase();
            let matched: Vec<&SkillTarget> = targets
                .iter()
                .filter(|t| t.label == needle || t.label.starts_with(&format!("{needle} ")))
                .collect();
            if matched.is_empty() {
                anyhow::bail!(
                    "unknown client '{c}'; supported: claude, codex, cursor, trae, opencode, agents, gemini, all (or use --dir <path>)"
                );
            }
            matched
        }
        None => {
            let detected: Vec<&SkillTarget> = targets
                .iter()
                .filter(|t| t.detect_root.is_dir() || t.skill_path.is_file())
                .collect();
            if detected.is_empty() {
                // 未探测到任何客户端目录时，默认装到 Claude/通用路径并给提示
                targets.iter().take(1).collect()
            } else {
                detected
            }
        }
    };

    for t in &selected {
        let status = write_skill_atomic(&t.skill_path)?;
        println!("✓ [{}] {} — {}", t.label, t.skill_path.display(), status);
    }

    if client.is_none() && selected.len() == 1 && !selected[0].detect_root.is_dir() {
        println!(
            "hint: use `--client <claude|codex|cursor|trae|opencode|agents|gemini|all>` or `--dir <path>` to target other clients."
        );
    }
    Ok(())
}

fn cmd_skill_status() -> Result<()> {
    let embedded_ver = parse_skill_version(EMBEDDED_SKILL_MD).unwrap_or_else(|| CURRENT_VERSION.into());
    println!("TermBridge binary: v{CURRENT_VERSION} (embedded SKILL.md: v{embedded_ver})");
    println!("{:-<72}", "");

    let mut targets = known_skill_targets(false)?;
    if let Ok(proj) = known_skill_targets(true) {
        for p in proj {
            if !targets.iter().any(|t| t.skill_path == p.skill_path) {
                targets.push(p);
            }
        }
    }

    let mut installed_count = 0usize;
    let mut outdated_count = 0usize;
    for t in &targets {
        if !t.skill_path.is_file() {
            continue;
        }
        installed_count += 1;
        let content = std::fs::read_to_string(&t.skill_path).unwrap_or_default();
        let ver = parse_skill_version(&content).unwrap_or_else(|| "unknown".into());
        if ver == embedded_ver {
            println!("✓ {:<18} v{:<8} {}", t.label, ver, t.skill_path.display());
        } else {
            outdated_count += 1;
            println!(
                "! {:<18} v{:<8} {} (outdated, binary is v{embedded_ver})",
                t.label,
                ver,
                t.skill_path.display()
            );
        }
    }

    if installed_count == 0 {
        println!("(no installed SKILL.md found in standard client directories)");
        println!("hint: run `termbridge skill install` to install it automatically.");
    } else if outdated_count > 0 {
        println!("\nhint: run `termbridge skill install` to sync outdated SKILL.md files.");
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// doctor（本机环境一键自检）
// ───────────────────────────────────────────────────────────────────────────

fn find_sibling_bin(exe: &Path, name: &str) -> Option<PathBuf> {
    let fname = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Some(dir) = exe.parent() {
        let p = dir.join(&fname);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(canon) = std::fs::canonicalize(exe) {
        if let Some(dir) = canon.parent() {
            let p = dir.join(&fname);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(all(unix, not(target_os = "macos")))]
fn find_in_path(cmd: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn cmd_doctor() -> Result<()> {
    let mut errors = 0usize;
    let mut warnings = 0usize;

    println!("TermBridge Doctor — v{CURRENT_VERSION}");
    println!("{:-<72}", "");

    // 1. 当前二进制路径
    let exe = std::env::current_exe().ok();
    match &exe {
        Some(p) => {
            let canon = std::fs::canonicalize(p).ok();
            if let Some(ref c) = canon {
                if c != p {
                    println!("✓ binary           {} -> {}", p.display(), c.display());
                } else {
                    println!("✓ binary           {}", p.display());
                }
            } else {
                println!("✓ binary           {}", p.display());
            }
        }
        None => {
            errors += 1;
            println!("✗ binary           cannot determine current_exe()");
        }
    }

    // 2. termbridge-mcp 同目录检查
    if let Some(ref p) = exe {
        match find_sibling_bin(p, "termbridge-mcp") {
            Some(mcp) => println!("✓ termbridge-mcp   {}", mcp.display()),
            None => {
                errors += 1;
                println!("✗ termbridge-mcp   not found next to termbridge binary");
            }
        }
    }

    // 3. termbridge-auth-helper & 凭据弹窗通道
    let helper_env = std::env::var("TERMBRIDGE_AUTH_HELPER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let helper_path = helper_env
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| exe.as_deref().and_then(|p| find_sibling_bin(p, "termbridge-auth-helper")));
    match helper_path {
        Some(h) => println!("✓ auth-helper      {}", h.display()),
        None => {
            warnings += 1;
            println!(
                "! auth-helper      not found (bootstrap_host / auth=password will fail; \
                 place termbridge-auth-helper next to termbridge-mcp)"
            );
        }
    }
    #[cfg(windows)]
    println!("✓ prompt channel   Windows CredUI (or TERMBRIDGE_ASKPASS if set)");
    #[cfg(target_os = "macos")]
    println!("✓ prompt channel   macOS osascript (or TERMBRIDGE_ASKPASS if set)");
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let askpass = std::env::var("TERMBRIDGE_ASKPASS")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let gui_tool = ["zenity", "kdialog", "yad"]
            .into_iter()
            .find(|t| find_in_path(t).is_some());
        if let Some(ap) = askpass {
            println!("✓ prompt channel   TERMBRIDGE_ASKPASS={ap}");
        } else if let Some(tool) = gui_tool {
            println!("✓ prompt channel   {tool} (GUI) + /dev/tty fallback");
        } else {
            warnings += 1;
            println!(
                "! prompt channel   no zenity/kdialog/yad on PATH (headless /dev/tty only; \
                 install zenity for desktop GUI password prompts)"
            );
        }
    }

    // 4. agentd（persistent=true 可选依赖）
    let mut found_agentd: Vec<String> = Vec::new();
    for target in ["linux-x86_64", "linux-aarch64"] {
        let rel = PathBuf::from("resources/agentd")
            .join(target)
            .join("termbridge-agentd");
        let bundled = exe.as_deref().and_then(|p| {
            p.parent()
                .map(|d| d.join(&rel))
                .filter(|c| c.is_file())
                .or_else(|| {
                    std::fs::canonicalize(p)
                        .ok()
                        .and_then(|c| c.parent().map(|d| d.join(&rel)))
                        .filter(|c| c.is_file())
                })
        });
        if bundled.is_some() {
            found_agentd.push(format!("{target} (bundled)"));
        }
    }
    if found_agentd.is_empty() {
        warnings += 1;
        println!(
            "! agentd           not bundled (persistent=true unavailable; standard sessions work)"
        );
    } else {
        println!("✓ agentd           {}", found_agentd.join(", "));
    }

    // 5. OpenSSH + ~/.ssh/config
    match std::process::Command::new("ssh").arg("-V").output() {
        Ok(out) => {
            let ver = String::from_utf8_lossy(&out.stderr);
            let first = ver
                .lines()
                .next()
                .or_else(|| std::str::from_utf8(&out.stdout).ok().and_then(|s| s.lines().next()))
                .unwrap_or("unknown")
                .trim();
            println!("✓ openssh          {first}");
        }
        Err(e) => {
            errors += 1;
            println!("✗ openssh          `ssh` not found in PATH ({e})");
        }
    }
    let hosts = HostManager::new().list_hosts();
    let ssh_cfg = dirs::home_dir().map(|h| h.join(".ssh/config"));
    if hosts.is_empty() {
        warnings += 1;
        println!(
            "! ssh config       0 hosts discovered ({})",
            ssh_cfg
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "~/.ssh/config".into())
        );
    } else {
        println!(
            "✓ ssh config       {} host(s) discovered",
            hosts.len()
        );
    }

    // 6. hosts.toml（HostPolicyResolver）
    let policy_path = default_config_path();
    let resolver = HostPolicyResolver::load_from(&policy_path);
    if resolver.is_corrupt() {
        errors += 1;
        println!(
            "✗ host policy      CORRUPT (fail-closed: SFTP denied!) — fix {}",
            policy_path.display()
        );
    } else if !policy_path.is_file() {
        println!(
            "✓ host policy      default (no {} — auth=auto, session=standard)",
            policy_path.display()
        );
    } else {
        println!(
            "✓ host policy      {} host(s) configured ({})",
            resolver.list_configured_hosts().len(),
            policy_path.display()
        );
    }

    // 7. Control IPC & 运行中的 MCP 实例
    let instances = termbridge::transport::control::InstanceRegistry::list_instances();
    println!(
        "✓ control ipc      {} live termbridge-mcp instance(s)",
        instances.len()
    );

    // 8. SKILL.md 同步状态
    let embedded_ver = parse_skill_version(EMBEDDED_SKILL_MD).unwrap_or_else(|| CURRENT_VERSION.into());
    let mut skill_found = 0usize;
    let mut skill_stale = 0usize;
    if let Ok(mut targets) = known_skill_targets(false) {
        if let Ok(proj) = known_skill_targets(true) {
            for p in proj {
                if !targets.iter().any(|t| t.skill_path == p.skill_path) {
                    targets.push(p);
                }
            }
        }
        for t in targets {
            if t.skill_path.is_file() {
                skill_found += 1;
                let content = std::fs::read_to_string(&t.skill_path).unwrap_or_default();
                if parse_skill_version(&content).as_deref() != Some(embedded_ver.as_str()) {
                    skill_stale += 1;
                }
            }
        }
    }
    if skill_found == 0 {
        warnings += 1;
        println!("! SKILL.md         not installed (run `termbridge skill install`)");
    } else if skill_stale > 0 {
        warnings += 1;
        println!(
            "! SKILL.md         {skill_stale}/{skill_found} outdated vs v{embedded_ver} (run `termbridge skill install`)"
        );
    } else {
        println!("✓ SKILL.md         {skill_found} installation(s) synced with v{embedded_ver}");
    }

    // 9. 实时在线版本检查（3s 超时，尊重 TERMBRIDGE_NO_UPDATE_CHECK=1）
    if termbridge::infrastructure::update_check::is_disabled() {
        println!("✓ latest version   check disabled (TERMBRIDGE_NO_UPDATE_CHECK)");
    } else {
        match termbridge::infrastructure::update_check::check_latest_live(
            std::time::Duration::from_secs(3),
        ) {
            Ok(info) if info.update_available => {
                warnings += 1;
                println!(
                    "! latest version   v{} -> v{} available (run `termbridge update`)",
                    info.current, info.latest
                );
            }
            Ok(info) => {
                println!(
                    "✓ latest version   v{} (up to date, via {})",
                    info.latest,
                    info.install_method.label()
                );
            }
            Err(_) => {
                println!("! latest version   unreachable (offline or GitHub API throttled)");
            }
        }
    }

    println!("{:-<72}", "");
    if errors > 0 {
        anyhow::bail!("doctor found {errors} error(s) and {warnings} warning(s)");
    } else if warnings > 0 {
        println!("OK with {warnings} warning(s).");
    } else {
        println!("All checks passed.");
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// update（主动检查新版本并输出精准升级命令）
// ───────────────────────────────────────────────────────────────────────────

fn cmd_update(check_only: bool) -> Result<()> {
    let info = termbridge::infrastructure::update_check::check_latest_live(
        std::time::Duration::from_secs(10),
    )
    .map_err(|e| anyhow::anyhow!("failed to query latest TermBridge release: {e}"))?;

    println!("Current version : v{}", info.current);
    println!("Latest version  : v{}", info.latest);
    println!("Install channel : {}", info.install_method.label());

    if info.update_available {
        println!("\nUpdate available: v{} -> v{}", info.current, info.latest);
        println!("Upgrade command :");
        println!("  {}", info.install_method.upgrade_command());
        println!("\nAfter upgrading, sync your local SKILL.md:");
        println!("  termbridge skill install");
        if check_only {
            std::process::exit(1);
        }
    } else {
        println!("\n✓ TermBridge is up to date.");
    }
    Ok(())
}
