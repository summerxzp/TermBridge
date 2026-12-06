//! termbridge-agentd：远端 daemon 入口（ADR-0004 §3）
//!
//! 三模式 CLI：
//! - bootstrap：fork daemon，stdio 返回握手信息（SSH channel 启动用）
//! - proxy：stdio ↔ socket 字节流透传（client 经 SSH channel 接入 daemon）
//! - serve：直接跑 daemon（前台，调试用）

mod buffer;
mod daemonize;
mod protocol;
mod pty;
mod rpc;
mod session;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::{info, warn};

use crate::protocol::{BUILD_VERSION, PROTOCOL_VERSION};
use crate::rpc::{gen_daemon_id, RpcServer};
use crate::session::SessionManager;

// ───────────────────────────────────────────────────────────────────────────
// CLI
// ───────────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "termbridge-agentd", version, about = "TermBridge 远端 daemon")]
struct Cli {
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Bootstrap 模式：fork daemon，stdio 返回握手信息
    Bootstrap {
        /// Unix socket 路径（默认 $XDG_RUNTIME_DIR/termbridge.sock 或 ~/.local/share/termbridge/termbridge.sock）
        #[arg(long)]
        sock: Option<PathBuf>,
    },
    /// Proxy 模式：stdio ↔ socket 字节流透传
    Proxy {
        #[arg(long)]
        sock: Option<PathBuf>,
    },
    /// Serve 模式：直接跑 daemon（前台，调试用）
    Serve {
        #[arg(long)]
        sock: Option<PathBuf>,
    },
}

// ───────────────────────────────────────────────────────────────────────────
// main
// ───────────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    // 日志输出到 stderr：proxy 模式下 stdout 是 framed 协议流、bootstrap 模式下 stdout
    // 是 client 解析的 JSON 握手，任何 warn/error 日志打到 stdout 都会使流失步
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.mode {
        Mode::Bootstrap { sock } => bootstrap(sock).await,
        Mode::Proxy { sock } => proxy(sock).await,
        Mode::Serve { sock } => serve(sock).await,
    }
}

// ───────────────────────────────────────────────────────────────────────────
// bootstrap
// ───────────────────────────────────────────────────────────────────────────

/// bootstrap 模式：加文件锁防并发竞态，检查 daemon 是否已运行 → 否则 spawn serve
async fn bootstrap(sock: Option<PathBuf>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;

    let socket_path = sock.unwrap_or_else(default_socket_path);
    let pid_path = default_pid_path();

    // 确保 runtime 目录存在并收紧权限（0700）
    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    if let Some(parent) = pid_path.parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }

    // 用 flock 串行化并发 bootstrap，避免双 spawn 覆盖 socket/pid 留下孤儿 daemon
    let lock_path = pid_path
        .parent()
        .map(|p| p.join("bootstrap.lock"))
        .unwrap_or_else(|| PathBuf::from("/tmp/termbridge-bootstrap.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .ok();
    if let Some(ref f) = lock_file {
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_EX);
        }
    }

    // 检查 socket 是否已活跃（connect 试一下）
    if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
        // daemon 已运行，直接返回现有信息
        let resp = serde_json::json!({
            "daemon_id": "existing",
            "socket": socket_path,
            "protocol_version": PROTOCOL_VERSION,
            "build": BUILD_VERSION,
        });
        println!("{}", resp);
        return Ok(());
    }

    // daemon 未运行，spawn 独立 serve 进程
    // 不用 fork+continue：在 tokio runtime 内 fork，子进程继承父进程的多线程 runtime
    // 状态（锁、tokio 内部状态），导致死锁。spawn 全新进程有干净的 runtime。
    let daemon_id = gen_daemon_id();
    let exe = std::env::current_exe().context("获取当前 exe 路径失败")?;
    let child = daemonize::spawn_serve_process(&exe, &socket_path.to_string_lossy(), &daemon_id)?;
    let child_pid = child.id();
    // detach：forget 防止 Drop kill 子进程，让 serve 进程独立存活
    std::mem::forget(child);

    // 写 pid 文件
    std::fs::write(&pid_path, format!("{}", child_pid))
        .with_context(|| format!("写 pid 文件失败: {:?}", pid_path))?;

    // 等待子进程 socket 就绪（最多 3 秒），超时必须显式失败，不能伪装成功
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    drop(lock_file);

    if !ready {
        anyhow::bail!(
            "agentd serve (pid {}) 未能在 3s 内就绪: socket {:?} 无法连接",
            child_pid,
            socket_path
        );
    }

    // 父进程：写 stdout 握手响应后 exit（SSH channel 关闭）
    let resp = serde_json::json!({
        "daemon_id": daemon_id,
        "socket": socket_path,
        "protocol_version": PROTOCOL_VERSION,
        "build": BUILD_VERSION,
    });
    println!("{}", resp);
    std::process::exit(0);
}

// ───────────────────────────────────────────────────────────────────────────
// proxy
// ───────────────────────────────────────────────────────────────────────────

/// proxy 模式：stdio ↔ socket 双向字节流透传
async fn proxy(sock: Option<PathBuf>) -> Result<()> {
    use tokio::io::AsyncWriteExt;

    let socket_path = sock.unwrap_or_else(default_socket_path);
    let mut socket = tokio::net::UnixStream::connect(&socket_path)
        .await
        .with_context(|| format!("connect socket 失败: {:?}", socket_path))?;

    // split socket + stdin/stdout
    let (mut socket_read, mut socket_write) = socket.split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let to_socket = async {
        let r = tokio::io::copy(&mut stdin, &mut socket_write).await;
        let _ = socket_write.shutdown().await;
        r
    };
    let to_stdout = async {
        let r = tokio::io::copy(&mut socket_read, &mut stdout).await;
        let _ = stdout.flush().await;
        r
    };
    tokio::pin!(to_socket);
    tokio::pin!(to_stdout);

    // stdin 先 EOF：半关闭写端后短暂排空在途响应再退；
    // socket 先 EOF：flush stdout 后直接 exit(0)，避免 tokio runtime 退出时阻塞等
    // blocking pool 里挂在 read(0) 上的 stdin 线程。
    tokio::select! {
        res = &mut to_socket => {
            if let Err(e) = res {
                warn!("stdin → socket 透传错误: {}", e);
            }
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), &mut to_stdout).await;
            Ok(())
        }
        res = &mut to_stdout => {
            if let Err(e) = res {
                warn!("socket → stdout 透传错误: {}", e);
            }
            std::process::exit(0);
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// serve
// ───────────────────────────────────────────────────────────────────────────

/// serve 模式：前台直接跑 daemon（调试用，不 fork）
async fn serve(sock: Option<PathBuf>) -> Result<()> {
    let socket_path = sock.unwrap_or_else(default_socket_path);
    // 确保 runtime 目录存在
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let session_mgr = Arc::new(SessionManager::new());
    // 从环境变量读 daemon_id（bootstrap spawn 时设置），没有则自动生成（手动 serve 调试用）
    let daemon_id = std::env::var("TERMBRIDGE_DAEMON_ID").unwrap_or_else(|_| gen_daemon_id());
    let server = RpcServer::new_with_id(session_mgr, daemon_id);
    info!(?socket_path, "serve 模式启动（前台）");
    server.serve(socket_path).await
}

// ───────────────────────────────────────────────────────────────────────────
// 路径解析
// ───────────────────────────────────────────────────────────────────────────

/// 默认 socket 路径：优先 $XDG_RUNTIME_DIR/termbridge.sock，回退 ~/.local/share/termbridge/termbridge.sock
fn default_socket_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(xdg).join("termbridge.sock");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/share/termbridge/termbridge.sock")
}

/// 默认 PID 文件路径：~/.local/share/termbridge/agentd.pid
fn default_pid_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local/share/termbridge/agentd.pid")
}
