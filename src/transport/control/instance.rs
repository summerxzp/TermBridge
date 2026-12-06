//! Instance 发现机制（ADR-0018）。
//!
//! MCP Server 启动时创建 instance 文件，CLI 通过扫描发现运行中的 MCP Server。
//!
//! 文件位置：
//! - Linux/macOS: $XDG_RUNTIME_DIR/termbridge/mcp-<instance>.json（未设置时回退系统临时目录）
//! - Windows: %TEMP%/termbridge/mcp-<instance>.json
//!
//! 文件内容：pid / endpoint / token / started_at / protocol_version
//! 文件权限（Unix）：0600，父目录由本进程新创建时 0700（文件含 token，不可全局可读）。
//! MCP Server 退出时删除文件（Drop 时尽力清理）。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Instance 信息（写入 discovery 文件）。
#[derive(Debug, Serialize, Deserialize)]
pub struct InstanceInfo {
    /// MCP Server 进程 PID
    pub pid: u32,
    /// 传输类型："unix_socket" | "named_pipe"
    pub transport: String,
    /// IPC 端点路径
    pub endpoint: String,
    /// 认证 token（随机生成，CLI 连接时需提供）
    pub token: String,
    /// 启动时间（Unix 毫秒）
    pub started_at: u64,
    /// 协议版本
    pub protocol_version: u32,
}

/// Instance 注册器：管理 discovery 文件的生命周期。
///
/// 创建时写文件，Drop 时删文件。
pub struct InstanceRegistry {
    info: InstanceInfo,
    file_path: PathBuf,
    cleaned_up: bool,
}

impl InstanceRegistry {
    /// 创建新 instance 并写入 discovery 文件。
    ///
    /// - `endpoint`: IPC 端点路径
    /// - `token`: 随机认证 token
    ///
    /// 权限（Unix）：文件写入后收紧为 0600（Windows 无 POSIX 权限模型，保持
    /// 默认 ACL 不变）；父目录由本进程新创建时收紧为 0700（`/tmp/termbridge`
    /// 回退路径默认 0755，目录列表 + 读文件会让同机其他用户拿到 token）。
    pub fn register(endpoint: String, token: String) -> std::io::Result<Self> {
        let instance_id = generate_instance_id();
        let file_path = instance_file_path(&instance_id);

        // 确保父目录存在并安全（Unix：0700 + 校验归属当前 euid 且非 symlink，防多用户劫持/DoS）
        if let Some(parent) = file_path.parent() {
            ensure_secure_control_dir(parent)?;
        }

        let info = InstanceInfo {
            pid: std::process::id(),
            transport: transport_name().to_string(),
            endpoint,
            token,
            started_at: now_millis(),
            protocol_version: 1,
        };

        let json = serde_json::to_string_pretty(&info)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        // 原子以 0600 权限创建 discovery 文件，消除先 0644 写再 chmod 的 token 泄露窗口（P0-9）
        write_private_file(&file_path, json.as_bytes())?;

        tracing::info!(
            file = %file_path.display(),
            pid = info.pid,
            "instance registered"
        );

        Ok(Self {
            info,
            file_path,
            cleaned_up: false,
        })
    }

    /// 获取 instance 信息。
    pub fn info(&self) -> &InstanceInfo {
        &self.info
    }

    /// 扫描所有运行中的 instance（静态方法，CLI 用）。
    ///
    /// 返回 discovery 目录下所有 instance 文件的信息。
    /// 自动过滤 PID 已不存在的 stale instance（尽力清理）。
    pub fn list_instances() -> Vec<InstanceInfo> {
        let dir = match instance_dir() {
            Some(d) => d,
            None => return Vec::new(),
        };

        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };

        let mut instances = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(info) = serde_json::from_str::<InstanceInfo>(&content) {
                    // 检查 PID 是否还活着
                    if is_pid_alive(info.pid) {
                        instances.push(info);
                    } else {
                        // 清理 stale instance 文件及残留 Unix socket（防 .sock 永久堆积，L2）
                        tracing::debug!(file = %path.display(), pid = info.pid, "cleaning stale instance");
                        let _ = std::fs::remove_file(&path);
                        if info.transport == "unix_socket" && info.endpoint.starts_with('/') {
                            let _ = std::fs::remove_file(&info.endpoint);
                        }
                    }
                }
            }
        }
        instances
    }
}

impl Drop for InstanceRegistry {
    fn drop(&mut self) {
        if !self.cleaned_up {
            let _ = std::fs::remove_file(&self.file_path);
            if self.info.transport == "unix_socket" && self.info.endpoint.starts_with('/') {
                let _ = std::fs::remove_file(&self.info.endpoint);
            }
            tracing::debug!(file = %self.file_path.display(), "instance file cleaned up");
        }
    }
}

/// 生成 8 字符随机 hex instance ID（避免同毫秒同 PID 冲突）。
fn generate_instance_id() -> String {
    let suffix: u32 = rand::random();
    format!("{}-{suffix:08x}", std::process::id())
}

/// 统一的 Control IPC / Instance discovery 目录（server.rs 与 instance.rs 共用，P0-9）。
///
/// - Linux/macOS：优先非空 `$XDG_RUNTIME_DIR/termbridge`，否则回退
///   `<temp_dir>/termbridge-<euid>`（按 UID 隔离，消除多用户 `/tmp/termbridge` 冲突/DoS）
/// - Windows：优先非空 `%TEMP%/termbridge`，否则回退 `<temp_dir>/termbridge`
pub(crate) fn control_dir() -> PathBuf {
    #[cfg(unix)]
    {
        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("termbridge");
            }
        }
        let uid = unsafe { libc_geteuid() };
        std::env::temp_dir().join(format!("termbridge-{uid}"))
    }
    #[cfg(not(unix))]
    {
        if let Ok(tmp) = std::env::var("TEMP") {
            let trimmed = tmp.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("termbridge");
            }
        }
        std::env::temp_dir().join("termbridge")
    }
}

/// 确保控制目录存在且安全（Unix：0700 创建 + 校验归属当前 euid 且非 symlink）。
pub(crate) fn ensure_secure_control_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if !dir.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir)?;
        }
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("control dir '{}' is not a real directory", dir.display()),
            ));
        }
        let my_uid = unsafe { libc_geteuid() };
        if meta.uid() != my_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "control dir '{}' owned by uid {}, expected {}",
                    dir.display(),
                    meta.uid(),
                    my_uid
                ),
            ));
        }
        if (meta.mode() & 0o077) != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// 原子以 0600 权限创建并写入私密文件（Unix 用 OpenOptions::mode(0o600)，无 0644 窗口）。
fn write_private_file(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(content)?;
    f.sync_all().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Instance discovery 目录（向后兼容薄包装）。
fn instance_dir() -> Option<PathBuf> {
    Some(control_dir())
}

/// Instance discovery 文件路径。
fn instance_file_path(instance_id: &str) -> PathBuf {
    control_dir().join(format!("mcp-{instance_id}.json"))
}

/// 传输类型名称。
fn transport_name() -> &'static str {
    if cfg!(target_os = "linux") || cfg!(target_os = "macos") {
        "unix_socket"
    } else {
        "named_pipe"
    }
}

/// 检查 PID 是否还活着（跨平台严格校验，避免误删存活实例或把僵尸/已退进程当存活）。
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        const ERROR_ACCESS_DENIED: i32 = 5;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // 权限不足（如提权 MCP Server）不能误判已死并删其 discovery 文件
                return std::io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_ACCESS_DENIED);
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut exit_code);
            CloseHandle(h);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if pid > i32::MAX as u32 {
            return false;
        }
        let ret = unsafe { libc_kill(pid as i32, 0) };
        if ret == 0 {
            // Linux 上进一步过滤 zombie（Z）进程
            #[cfg(target_os = "linux")]
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some(rparen) = stat.rfind(')') {
                    if stat[rparen + 1..].trim_start().starts_with('Z') {
                        return false;
                    }
                }
            }
            return true;
        }
        // EPERM（1）：进程存活但无权发信号（例如提权进程），绝不能删其 discovery 文件
        std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
}

/// 当前时间（Unix 毫秒）。
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// Unix syscall（避免主 crate 引入 libc 依赖）
#[cfg(not(target_os = "windows"))]
extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
    #[link_name = "geteuid"]
    fn libc_geteuid() -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_register_and_list() {
        // 注册一个 instance
        let registry = InstanceRegistry::register(
            "/tmp/test-termbridge.sock".into(),
            "test-token-123".into(),
        )
        .expect("register failed");

        // list 应包含刚注册的
        let instances = InstanceRegistry::list_instances();
        let found = instances.iter().find(|i| i.token == "test-token-123");
        assert!(found.is_some(), "应能发现刚注册的 instance");
        assert_eq!(found.unwrap().pid, std::process::id());

        // Drop 后应清理
        drop(registry);
        let instances = InstanceRegistry::list_instances();
        let found = instances.iter().find(|i| i.token == "test-token-123");
        assert!(found.is_none(), "Drop 后应清理 instance 文件");
    }

    #[test]
    fn instance_info_serialization() {
        let info = InstanceInfo {
            pid: 12345,
            transport: "unix_socket".into(),
            endpoint: "/tmp/test.sock".into(),
            token: "abc".into(),
            started_at: 1700000000000,
            protocol_version: 1,
        };
        let json = serde_json::to_string(&info).unwrap();
        let deserialized: InstanceInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.pid, 12345);
        assert_eq!(deserialized.token, "abc");
    }
}
