//! SessionManager —— 编排 domain Session + TerminalProvider（§4.3 / §5.4 / §6）
//!
//! 职责：
//! - `open_session(host)`：`ssh -G` 解析 → `provider.open()` → `Session::new()` → 存入 map
//! - `send_input` / `read_output` / `send_control` / `close_session`：委托给 Session
//! - `sftp_transfer`（Phase 1）：下转 handle 到 `SshTerminalHandle`，开 SFTP channel，路径策略检查，传输
//! - `list_sessions`：返回所有 Session 摘要
//!
//! Phase 0-C：`parking_lot::Mutex<HashMap>` 足够（并发量低）。
//! Phase 1：换 `DashMap`（无锁并发读写），新增 idleReaper + Lost session 清理。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::application::host_policy::{AuthMode, HostPolicyResolver, SessionMode};
use crate::application::path_policy::{PathPolicy, RemoteOperation};
use crate::application::policy::PolicyManager;
use crate::domain::credential::{
    CredentialError, CredentialProvider, NoopCredentialProvider, PasswordCredential,
    PasswordRequest,
};
use crate::domain::output::{ReadOutputParams, ReadOutputResult};
use crate::domain::policy::{Action, ApprovalMode, Decision};
use crate::domain::provider::{
    ControlKey, Host, HostName, OpenTerminalRequest, PtySize, TermError, TerminalProvider,
    TransferDirection,
};
use crate::domain::session::{Session, SessionId, SessionSummary};
use crate::domain::timeline::TimelineEvent;
use crate::infrastructure::daemon_proto::SessionInfo;
use crate::infrastructure::persistent::{
    PersistentProvider, PersistentTerminalHandle, RemoteDaemonRestartReport,
};
use crate::infrastructure::sftp::DirTransferReport;
use crate::infrastructure::ssh::SshTerminalHandle;
use crate::infrastructure::sshconfig;
use crate::infrastructure::username_store;

// ───────────────────────────────────────────────────────────────────────────
// idleReaper 配置常量（§7.4 Phase 1）
// ───────────────────────────────────────────────────────────────────────────

/// idleReaper 扫描间隔（秒）。借鉴 pty-mcp session.go 的 30s tick。
pub const IDLE_REAPER_INTERVAL_SECS: u64 = 30;
/// Session 空闲超时（秒）。超过此时间无活动 → idleReaper 关闭并移除。
/// 默认 1800 秒（30 分钟），借鉴 pty-mcp。
pub const IDLE_TIMEOUT_SECS: u64 = 1800;

// ───────────────────────────────────────────────────────────────────────────
// Phase 5-B：远端环境检测 DTO
// ───────────────────────────────────────────────────────────────────────────

/// 远端环境信息（Phase 5-B）。
///
/// 由 `detect_remote_env` 通过 SSH exec 探测命令收集，供 Agent 了解
/// 远端 OS / shell / PATH / 已装工具，决定后续操作策略。
#[derive(Debug, Clone, Serialize)]
pub struct RemoteEnvInfo {
    /// `uname -a` 输出（OS 内核架构等信息）
    pub os: String,
    /// `$SHELL` 环境变量（默认 shell 路径）
    pub shell: String,
    /// `$PATH` 环境变量
    pub path: String,
    /// 已装工具列表
    pub tools: Vec<ToolInfo>,
}

/// 远端已装工具信息（Phase 5-B）。
#[derive(Debug, Clone, Serialize)]
pub struct ToolInfo {
    /// 工具名（如 "python"、"node"）
    pub name: String,
    /// `which` 输出的绝对路径；未安装时为空串
    pub path: String,
    /// 是否已安装
    pub installed: bool,
}

/// 重连结果（Phase 6-A，ADR-0010）。
///
/// Agent 调用 `reconnect_session` 后根据 `status` 字段判断结果：
/// - `reconnected`：重连成功，session_id 可继续使用（buffer 从新开始）
/// - `not_lost`：session 非 Lost 状态，无需重连
/// - `failed`：重连失败（旧 session 已 close，需 open_session 新建）
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReconnectResult {
    /// 重连成功
    Reconnected {
        session_id: String,
        host: String,
        /// 是否恢复了工作目录（MVP 恒为 false，ADR-0010 §5）
        cwd_restored: bool,
    },
    /// session 非 Lost 状态
    NotLost {
        session_id: String,
        current_state: String,
    },
    /// 重连失败
    Failed { session_id: String, reason: String },
}

/// SessionManager：管理所有活跃 Session。
///
/// 持有 `Arc<dyn TerminalProvider>`（通常是 `SshProvider`），
/// open_session 时创建 Session，close_session 时移除。
///
/// Phase 1：
/// - `sessions` 换 `Arc<DashMap>`（无锁并发读写，适合多 session 并发）
/// - 新增 idleReaper task（每 30s 扫描，关闭空闲超 30min 的 session）
/// - send_input / read_output 检测到 Lost session 时从 map 移除（防泄漏）
pub struct SessionManager {
    /// DashMap 支持并发读写无锁。Arc 包裹让 idleReaper task 持有 clone。
    sessions: Arc<DashMap<SessionId, Arc<Session>>>,
    provider: Arc<dyn TerminalProvider>,
    counter: AtomicU64,
    /// SFTP 路径策略（ADR-0005 §4）。默认 cwd + 全放行。
    path_policy: PathPolicy,
    /// 危险动作拦截策略链（PLAN.md §8，Phase 2）。默认 [DefaultPolicy]。
    policy: Arc<PolicyManager>,
    /// Host Policy 解析器（ADR-0017，Phase 9）。
    ///
    /// open_session 未显式指定 persistent 时，从这里解析 per-host 默认值
    /// （优先级：explicit > host policy > system default，ADR-0017 §2.4）。
    /// 只读不写（ADR-0017 §2.2 不可变原则）。
    host_policy: HostPolicyResolver,
    /// CredentialProvider（ADR-0009 / ADR-0017 §2.3）。
    ///
    /// `auth=password` 时通过它请求密码（不持久化、不部署 key）。
    /// `new()` 系列默认 `NoopCredentialProvider`（返回 Unsupported）；
    /// 生产入口（main.rs）注入 `HelperCredentialProvider`。
    credential_provider: Arc<dyn CredentialProvider>,
    /// idleReaper task 句柄。Drop 时 abort 防泄漏。
    idle_reaper_task: Mutex<Option<JoinHandle<()>>>,
    /// 正在重连中的 session_id 集合，防止对同一 Lost session 并发 reconnect 泄漏连接。
    reconnecting: Mutex<std::collections::HashSet<String>>,
}

impl SessionManager {
    pub fn new(provider: Arc<dyn TerminalProvider>) -> Self {
        Self::build(
            provider,
            PathPolicy::default_from_cwd(),
            Arc::new(PolicyManager::with_default()),
            HostPolicyResolver::empty(),
            Arc::new(NoopCredentialProvider),
        )
    }

    /// 用自定义路径策略构造（测试 / 配置覆盖用）。
    pub fn with_path_policy(provider: Arc<dyn TerminalProvider>, path_policy: PathPolicy) -> Self {
        Self::build(
            provider,
            path_policy,
            Arc::new(PolicyManager::with_default()),
            HostPolicyResolver::empty(),
            Arc::new(NoopCredentialProvider),
        )
    }

    /// 用自定义路径策略 + Policy 链构造（Phase 2，测试 / 配置覆盖用）。
    pub fn with_policy(
        provider: Arc<dyn TerminalProvider>,
        path_policy: PathPolicy,
        policy: Arc<PolicyManager>,
    ) -> Self {
        Self::build(
            provider,
            path_policy,
            policy,
            HostPolicyResolver::empty(),
            Arc::new(NoopCredentialProvider),
        )
    }

    /// 用自定义 Host Policy 解析器 + CredentialProvider 构造（ADR-0017，生产接线用）。
    ///
    /// 生产入口（src/main.rs）用 `HostPolicyResolver::load_default()` 加载
    /// hosts.toml，并注入 `HelperCredentialProvider`（与 BootstrapHost 共享同一
    /// Arc）。`new()` / `with_path_policy` / `with_policy` 保持空解析器 +
    /// NoopCredentialProvider，测试不依赖真实用户配置 / 弹窗。
    pub fn with_host_policy(
        provider: Arc<dyn TerminalProvider>,
        host_policy: HostPolicyResolver,
        credential_provider: Arc<dyn CredentialProvider>,
    ) -> Self {
        Self::build(
            provider,
            PathPolicy::default_from_cwd(),
            Arc::new(PolicyManager::with_default()),
            host_policy,
            credential_provider,
        )
    }

    fn build(
        provider: Arc<dyn TerminalProvider>,
        path_policy: PathPolicy,
        policy: Arc<PolicyManager>,
        host_policy: HostPolicyResolver,
        credential_provider: Arc<dyn CredentialProvider>,
    ) -> Self {
        let sessions = Arc::new(DashMap::new());

        // spawn idleReaper task：每 30s 扫描，关闭空闲超 30min 的 session（§7.4 Phase 1）
        let reaper_sessions = Arc::clone(&sessions);
        let idle_reaper_task = tokio::spawn(async move {
            idle_reaper_loop(reaper_sessions).await;
        });

        Self {
            sessions,
            provider,
            counter: AtomicU64::new(0),
            path_policy,
            policy,
            host_policy,
            credential_provider,
            idle_reaper_task: Mutex::new(Some(idle_reaper_task)),
            reconnecting: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// 打开一个新 Session（§6 open_session 工具的后端）。
    ///
    /// 流程：解析策略 → `ssh -G <alias>` → （password 路径弹密码）→ `provider.open()` →
    /// `Session::new()` → 存入 map。返回 session_id 供后续操作引用。
    ///
    /// - `persistent=None`：走 host policy（ADR-0017 §2.4：explicit > host policy >
    ///   system default），未配置时 system default = standard
    /// - `persistent=Some(false)`：Interactive Session（Phase 1/2 路径，SSH 直连 PTY）
    /// - `persistent=Some(true)`：Persistent Session（Phase 3 路径，远端 daemon 托管 PTY，ADR-0004）
    ///   `name` 仅 persistent 模式有效，作为远端 session 可读标签
    ///
    /// auth 只来自 host policy（MCP schema 无 auth 参数——ADR-0009 禁止密码进
    /// tool arguments）。`auth=password` 时经 CredentialProvider 请求密码（可能
    /// 触发用户 prompt，ADR-0017 §2.7），密码不持久化、不部署 key。对话框中
    /// 用户可编辑用户名：确认值优先于 config User，认证成功后记入
    /// username_store 作为该 host 默认（下次连接免填，最新优先）。
    pub async fn open_session(
        &self,
        host_alias: &HostName,
        pty_size: Option<PtySize>,
        persistent: Option<bool>,
        name: Option<String>,
    ) -> Result<SessionId, TermError> {
        tracing::info!(host = %host_alias, persistent = ?persistent, "open_session: resolving ssh config");

        // 1. 解析 session 模式 + auth 模式（ADR-0017 §2.4：explicit > host policy > default）
        let session_mode = self.resolve_session_mode(host_alias, persistent);
        let auth_mode = self.resolve_auth_mode(host_alias);

        // 2. 组合校验（ADR-0017 §2.3）：password + persistent 不支持。
        //    必须在 credential prompt 之前拒绝——用户不应为注定失败的请求输入密码。
        Self::validate_auth_session_combo(auth_mode, session_mode)?;

        // 3. ssh -G 解析（ADR-0006：复用 OpenSSH 完整 config 解析；
        //    内部应用记忆用户名优先于 config User，见 sshconfig::resolve 文档）
        let mut host = sshconfig::resolve(host_alias).await?;

        // 4. password 路径：经 CredentialProvider 请求密码（ADR-0017 §2.3）。
        //    Secret 仅在 SSH 认证瞬间 reveal()；provider.open 返回后 request drop → Zeroize。
        //    对话框中用户可能编辑用户名（Windows CredUI in/out 缓冲）——
        //    有效用户名 = 对话框确认值（None 回退 config User），并在认证成功后
        //    记入 username_store（下次连接作为该 host 默认，最新优先）。
        //    Key / Auto 路径不弹密码，无新信息，不记忆。
        let password = match auth_mode {
            AuthMode::Password => Some(self.request_password(&host).await?),
            AuthMode::Key | AuthMode::Auto => None,
        };

        // 有效用户名写回 host.user：OpenTerminalRequest 携带 host.user 进入
        // SSH 认证——这是自定义用户名真正对 session 生效的地方
        if let Some(cred) = password.as_ref() {
            let effective = cred.user.clone().unwrap_or_else(|| host.user.clone());
            if effective != host.user {
                tracing::info!(
                    host = %host.hostname,
                    config_user = %host.user,
                    effective_user = %effective,
                    "用户在凭据对话框中修改了用户名"
                );
                host.user = effective;
            }
        }

        // 5. Provider 创建 Terminal Backend
        //    persistent=false → SshProvider 路径（SSH connect + auth + PTY + shell）
        //    persistent=true  → PersistentProvider 路径（check/deploy/bootstrap daemon + session.create）
        let persistent = matches!(session_mode, SessionMode::Persistent);
        tracing::info!(
            host = %host.name,
            hostname = %host.hostname,
            port = host.port,
            user = %host.user,
            persistent,
            auth = ?auth_mode,
            "open_session: resolved, connecting"
        );
        let pty_size = pty_size.unwrap_or_default();
        // password 路径：只把 Secret 传给 provider（用户名已写回 host.user）
        let password_secret = password.map(|cred| cred.secret);
        let handle = self
            .provider
            .open(OpenTerminalRequest {
                host: host.clone(),
                pty_size,
                persistent,
                name: name.clone(),
                password: password_secret,
            })
            .await?;

        // password 路径认证成功：记住该 host 的用户名（仅当不是显式 user@host 别名）
        if auth_mode == AuthMode::Password && !host_alias.contains('@') {
            username_store::remember(&host.hostname, &host.user);
        }

        // 6. 创建 Session（保留人类可读 name，内部 spawn PTY read task）
        let id = self.next_session_id();
        let session = Arc::new(Session::with_name(
            id.clone(),
            host.name.clone(),
            name,
            pty_size,
            handle,
        ));

        self.sessions.insert(id.clone(), session);
        tracing::info!(session = %id, host = %host.name, "open_session: ready");
        Ok(id)
    }

    /// 解析 open_session 的最终 auth 模式（ADR-0017 §2.4 优先级）。
    ///
    /// explicit_auth 恒为 None：MCP schema 无 auth 参数（ADR-0009 禁止密码进
    /// tool arguments），auth 只来自 host policy / system default（auto = key-only）。
    fn resolve_auth_mode(&self, host_alias: &str) -> AuthMode {
        self.host_policy.resolve(host_alias, None, None).auth
    }

    /// 组合校验（ADR-0017 §2.3）：`auth=password` + `session=persistent` 不支持。
    ///
    /// 必须在 credential prompt 之前调用——用户不应为注定失败的请求输入密码。
    /// 显式失败（InvalidArgument + 修复建议），**不做静默降级**：不把用户显式
    /// 请求的 persistent session 悄悄变成 standard（ADR-0017 §2.3 禁止）。
    fn validate_auth_session_combo(auth: AuthMode, session: SessionMode) -> Result<(), TermError> {
        if auth == AuthMode::Password && session == SessionMode::Persistent {
            return Err(TermError::InvalidArgument(
                "auth=password with session=persistent is not supported: password \
                 authentication is supported for standard SSH sessions; persistent \
                 sessions require key-based unattended SSH authentication. Use \
                 auth=password + session=standard, or auth=key + session=persistent \
                 (ADR-0017 §2.3)"
                    .into(),
            ));
        }
        Ok(())
    }

    /// 经 CredentialProvider 请求密码（ADR-0017 §2.3 auth=password）。
    ///
    /// 返回 [`PasswordCredential`]：密码 + 对话框中实际确认/编辑的用户名
    /// （None = helper 未提供，调用方回退 host.user）。
    ///
    /// 错误映射（与 bootstrap_host 一致，ADR-0009）：
    /// - 用户取消 → `AuthFailed`（认证未发生）
    /// - helper 失败 / 平台不支持 → `InvalidArgument`
    async fn request_password(&self, host: &Host) -> Result<PasswordCredential, TermError> {
        self.credential_provider
            .request_password(PasswordRequest {
                host: host.hostname.clone(),
                user: host.user.clone(),
                reason: "open_session: host policy auth=password (ADR-0017)".into(),
            })
            .await
            .map_err(|e| match e {
                CredentialError::Cancelled => TermError::AuthFailed,
                // 超时（ADR-0019）：认证未发生，映射 AuthFailed——Agent 应提示
                // 用户重新 open_session（用户在场时再试）
                CredentialError::Timeout(_) => TermError::AuthFailed,
                CredentialError::HelperFailed(msg) | CredentialError::Unsupported(msg) => {
                    TermError::InvalidArgument(msg)
                }
            })
    }

    /// 解析 open_session 的最终 session 模式（ADR-0017 §2.4 优先级）。
    ///
    /// `explicit`（persistent 显式参数）> host policy > system default（standard）。
    /// 纯函数便于单测——open_session 本身依赖 `ssh -G` 子进程，无法在单测中运行，
    /// 优先级逻辑收敛在此处测试。
    fn resolve_session_mode(&self, host_alias: &str, explicit: Option<bool>) -> SessionMode {
        self.host_policy
            .resolve(host_alias, None, explicit.map(SessionMode::from))
            .session
    }

    /// 写输入到 PTY（§4.6 契约 7：立即返回，不等命令完成）。
    ///
    /// Phase 2：调用 Policy 拦截危险命令（PLAN.md §8）。
    /// - Allow → 继续发送
    /// - Deny → 返回 `TermError::PolicyDenied`
    /// - Confirm → 返回 `TermError::PolicyNeedsConfirm`（Phase 2 MVP 等同 Deny）
    ///
    /// Policy 检查在 session 查找前——拒绝危险命令不泄漏 session 存在性。
    ///
    /// Phase 1：若返回 SessionClosed 且 session 已 Lost/Closed，从 map 移除防泄漏。
    pub async fn send_input(&self, session_id: &str, data: &[u8]) -> Result<(), TermError> {
        // Phase 4-B：tracing（debug 级别，截断长命令 + 转义换行，避免日志爆炸）
        let data_display = truncate_for_log(data, 200);
        tracing::debug!(session = %session_id, input = %data_display, "send_input");

        // Phase 2：Policy 拦截（PLAN.md §8）
        // 字节按 UTF-8 lossy 转字符串供 Policy 文本检查（best-effort）
        let data_str = String::from_utf8_lossy(data).into_owned();
        self.check_policy(&Action::SendInput {
            session_id: session_id.to_string(),
            data: data_str,
        })?;

        let session = self.get_session(session_id)?;
        match session.send_input(data).await {
            Ok(()) => Ok(()),
            Err(e) if matches!(e, TermError::SessionClosed(_)) => {
                self.cleanup_detached_session(session_id, &session);
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// 读取输出（§5.3 三模式 + §4.6 契约 3/4/5/11）。
    ///
    /// Phase 1：若返回 SessionClosed 且 session 已 Closed，从 map 移除防泄漏。
    pub async fn read_output(
        &self,
        session_id: &str,
        params: ReadOutputParams,
    ) -> Result<ReadOutputResult, TermError> {
        // Phase 4-B：tracing（debug 级别，记录读取模式）
        let mode = read_mode_name(&params);
        tracing::debug!(session = %session_id, mode = %mode, "read_output");
        let session = self.get_session(session_id)?;
        match session.read_output(params).await {
            Ok(r) => Ok(r),
            Err(e) if matches!(e, TermError::SessionClosed(_)) => {
                self.cleanup_detached_session(session_id, &session);
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// 发控制字符（§4.6 契约 8）。
    pub async fn send_control(&self, session_id: &str, key: ControlKey) -> Result<(), TermError> {
        // Phase 4-B：tracing（info 级别，低频重要操作）
        tracing::info!(session = %session_id, control = ?key, "send_control");
        let session = self.get_session(session_id)?;
        match session.send_control(key).await {
            Ok(()) => Ok(()),
            Err(e) if matches!(e, TermError::SessionClosed(_)) => {
                self.cleanup_detached_session(session_id, &session);
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    // ── 人类管理员 CLI raw mode（直接读写 PTY handle，绕过 OutputEngine buffer） ──

    /// 让 session 进入 raw mode：中止内部 read task，让外部可独占调用 `read_raw`。
    ///
    /// 调用后 OutputEngine buffer 不再更新（read task 已中止），`handle.read()`
    /// 可被 `read_raw` 独占调用，不会与内部 read_task 竞争。
    pub fn prepare_for_raw_mode(&self, session_id: &str) -> Result<(), TermError> {
        let session = self.get_session(session_id)?;
        session.abort_read_task();
        Ok(())
    }

    /// 直接从 PTY handle 读一批原始字节（供 CLI raw mode）。
    ///
    /// **必须先调 `prepare_for_raw_mode`**，否则会与 Session 内部 read_task 竞争
    /// `handle.read()`（两者都是单消费者，会交替拿到数据导致输出丢失）。
    /// `Ok(None)` = PTY EOF（远端 shell 退出 / 连接断开）。
    pub async fn read_raw(&self, session_id: &str) -> Result<Option<Bytes>, TermError> {
        let session = self.get_session(session_id)?;
        session.handle().read().await
    }

    /// 直接写字节到 PTY handle（供 CLI raw mode，不经过 Policy 拦截）。
    ///
    /// 与 `send_input` 的区别：不经过 Policy 拦截 / 不更新 timeline / 不 touch
    /// last_activity。CLI 是人类管理员工具，管理员自行承担命令风险。
    pub async fn write_raw(&self, session_id: &str, data: &[u8]) -> Result<(), TermError> {
        let session = self.get_session(session_id)?;
        session.handle().write(data).await
    }

    /// 调整 PTY 尺寸（window_change）。
    pub async fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), TermError> {
        // Phase 4-B：tracing（info 级别，低频重要操作）
        tracing::info!(session = %session_id, cols, rows, "resize");
        let session = self.get_session(session_id)?;
        match session.resize(PtySize { rows, cols }).await {
            Ok(()) => Ok(()),
            Err(e) if matches!(e, TermError::SessionClosed(_)) => {
                self.cleanup_detached_session(session_id, &session);
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// 关闭 Session（§4.6 契约 9：Session close 才结束远端 shell）。
    ///
    /// 幂等（MCP 工具契约 "Idempotent"，P3-2）：session 已被关闭并移除、或
    /// 从未存在 → 直接返回 Ok，Agent 重试安全。注意：不存在的 session 与
    /// 已关闭的 session 不可区分——两者目标状态一致（gone），都返回 Ok。
    pub async fn close_session(&self, session_id: &str) -> Result<(), TermError> {
        // Phase 4-B：tracing（info 级别，低频重要操作）
        tracing::info!(session = %session_id, "close_session");
        // DashMap::remove 返回 Option<(K, V)>，取 value；None → 已关闭/不存在，幂等返回
        let session = match self.sessions.remove(session_id) {
            Some((_, v)) => v,
            None => {
                tracing::info!(
                    session = %session_id,
                    "close_session: session 不存在或已关闭，幂等返回 Ok"
                );
                return Ok(());
            }
        };
        session.close().await
    }

    /// 解析 session 所属 host 的 hosts.toml 远端路径声明（ADR-0005 §4）；
    /// 未配置 → None（回退全局默认：`TERMBRIDGE_ALLOWED_REMOTE_PATHS` / `["/"]`）。
    fn remote_roots_for(&self, session_id: &str) -> Option<Vec<String>> {
        let host = self.get_session(session_id).ok()?.host().to_string();
        self.host_policy.allowed_remote_paths_for(&host)
    }

    /// SFTP 文件传输（Phase 1，§7.4 / ADR-0005 §4 / §5）。
    ///
    /// 流程：
    /// 1. get session → 下转 handle 到 `SshTerminalHandle`（不支持 SFTP 则报错）。
    /// 2. 开 SFTP channel（独立于 PTY channel）→ `SftpProvider`。
    /// 3. PathPolicy::check_local + check_remote（realpath 防穿越）。
    /// 4. 按 direction 调用 upload / download（download 内部原子写）。
    /// 5. drop SftpProvider（best-effort close channel）。
    ///
    /// Phase 1 约束：每次调用开新 SFTP channel（不做池化）。
    pub async fn sftp_transfer(
        &self,
        session_id: &str,
        direction: TransferDirection,
        local: PathBuf,
        remote: String,
    ) -> Result<(), TermError> {
        // Phase 2：Policy 拦截（PLAN.md §8）
        self.check_policy(&Action::SftpTransfer {
            direction,
            local: local.to_string_lossy().into_owned(),
            remote: remote.clone(),
        })?;

        // 1. 先校验 session 存在性，再校验本地路径（不需网络往返，避免提前开 SFTP channel 泄漏）
        let session = self.get_session(session_id)?;
        self.path_policy.check_local(local.as_path())?;

        // 2. 开 SFTP channel（支持 standard 和 persistent 会话）
        let sftp = self.open_sftp_for_session(session_id).await?;
        session.touch_last_activity();

        tracing::info!(
            session = %session_id,
            direction = direction.as_str(),
            local = ?local,
            remote = %remote,
            "sftp_transfer: starting"
        );

        // 3 + 4. 远端路径策略校验（返回展开/规范后的绝对路径，P0-8）→ 规范路径二次 Policy 复核 → 传输
        let result = async {
            let roots = self.remote_roots_for(session_id);
            let op = match direction {
                TransferDirection::Upload => RemoteOperation::Create,
                TransferDirection::Download => RemoteOperation::Read,
            };
            let resolved_remote = self
                .path_policy
                .check_remote_access(&remote, op, roots.as_deref(), &sftp)
                .await?;
            // 对规范化后的远端路径再跑一次 Policy（堵住符号链接/相对路径绕过 Confirm）
            self.check_policy(&Action::SftpTransfer {
                direction,
                local: local.to_string_lossy().into_owned(),
                remote: resolved_remote.clone(),
            })?;
            match direction {
                TransferDirection::Upload => sftp.upload(local.as_path(), &resolved_remote).await,
                TransferDirection::Download => {
                    sftp.download(&resolved_remote, local.as_path()).await
                }
            }
        }
        .await;

        // 5. 显式关闭 SFTP channel（无论策略或传输是否失败，绝不泄漏）
        let _ = sftp.close().await;

        result
    }

    // ── Phase 2：SFTP 目录 / 权限 / 列表 / 删除 ──────────────────

    /// SFTP 创建远端目录（Phase 2）。
    ///
    /// 流程与 sftp_transfer 一致：get session → 开 SFTP channel → 路径策略校验
    /// → mkdir → close。
    /// mkdir 的 remote_path 可能尚不存在，用 `check_remote_allow_new` 校验
    /// （先尝试 realpath，失败则校验父目录）。
    pub async fn sftp_mkdir(
        &self,
        session_id: &str,
        remote: String,
        mode: u32,
    ) -> Result<(), TermError> {
        let sftp = self.open_sftp_for_session(session_id).await?;
        if let Ok(sess) = self.get_session(session_id) {
            sess.touch_last_activity();
        }
        tracing::info!(
            session = %session_id,
            remote = %remote,
            mode = format!("{mode:o}"),
            "sftp_mkdir: starting"
        );

        // 路径策略校验：mkdir 目标可能不存在，用 Create 语义（返回规范远端路径）
        let result = async {
            let roots = self.remote_roots_for(session_id);
            let resolved_remote = self
                .path_policy
                .check_remote_access(&remote, RemoteOperation::Create, roots.as_deref(), &sftp)
                .await?;
            sftp.mkdir(&resolved_remote, mode).await
        }
        .await;

        let _ = sftp.close().await;
        result
    }

    /// SFTP 列远端目录（Phase 2）。
    ///
    /// 返回 `Vec<RemoteEntry>`。remote_path 必须存在（check_remote）。
    pub async fn sftp_list(
        &self,
        session_id: &str,
        remote: String,
    ) -> Result<Vec<crate::infrastructure::sftp::RemoteEntry>, TermError> {
        let sftp = self.open_sftp_for_session(session_id).await?;
        if let Ok(sess) = self.get_session(session_id) {
            sess.touch_last_activity();
        }
        tracing::info!(
            session = %session_id,
            remote = %remote,
            "sftp_list: starting"
        );

        let result = async {
            let roots = self.remote_roots_for(session_id);
            let resolved_remote = self
                .path_policy
                .check_remote_access(&remote, RemoteOperation::Read, roots.as_deref(), &sftp)
                .await?;
            sftp.list_dir(&resolved_remote).await
        }
        .await;

        let _ = sftp.close().await;
        result
    }

    /// SFTP 删除远端文件/目录（Phase 2）。
    ///
    /// - `recursive=false`：删除文件（用 remove_file）；若目标是目录会失败。
    /// - `recursive=true`：删除目录树（递归 list_dir → remove 子项 → rmdir）。
    ///
    /// Phase 2：Policy 拦截（PLAN.md §8）——递归删除系统目录 → Deny，
    /// 其他递归/非递归删除 → Confirm。
    pub async fn sftp_remove(
        &self,
        session_id: &str,
        remote: String,
        recursive: bool,
    ) -> Result<(), TermError> {
        // Phase 2：Policy 拦截（PLAN.md §8）
        self.check_policy(&Action::SftpRemove {
            remote: remote.clone(),
            recursive,
        })?;

        let sftp = self.open_sftp_for_session(session_id).await?;
        if let Ok(sess) = self.get_session(session_id) {
            sess.touch_last_activity();
        }
        tracing::info!(
            session = %session_id,
            remote = %remote,
            recursive,
            "sftp_remove: starting"
        );

        let result = async {
            let roots = self.remote_roots_for(session_id);
            let resolved_remote = self
                .path_policy
                .check_remote_access(&remote, RemoteOperation::Delete, roots.as_deref(), &sftp)
                .await?;
            self.check_policy(&Action::SftpRemove {
                remote: resolved_remote.clone(),
                recursive,
            })?;
            if recursive {
                sftp_remove_recursive(&sftp, &resolved_remote, 0).await
            } else {
                sftp.remove(&resolved_remote).await
            }
        }
        .await;

        let _ = sftp.close().await;
        result
    }

    /// SFTP 修改远端文件/目录权限（Phase 2）。
    ///
    /// `mode` 为 POSIX 权限位（如 `0o755`）。
    ///
    /// Phase 2：Policy 拦截（PLAN.md §8）——chmod 777 系统目录 → Confirm。
    pub async fn sftp_chmod(
        &self,
        session_id: &str,
        remote: String,
        mode: u32,
    ) -> Result<(), TermError> {
        // Phase 2：Policy 拦截（PLAN.md §8）
        self.check_policy(&Action::SftpChmod {
            remote: remote.clone(),
            mode: format!("{mode:o}"),
        })?;

        let sftp = self.open_sftp_for_session(session_id).await?;
        if let Ok(sess) = self.get_session(session_id) {
            sess.touch_last_activity();
        }
        tracing::info!(
            session = %session_id,
            remote = %remote,
            mode = format!("{mode:o}"),
            "sftp_chmod: starting"
        );

        let result = async {
            let roots = self.remote_roots_for(session_id);
            let resolved_remote = self
                .path_policy
                .check_remote_access(&remote, RemoteOperation::Chmod, roots.as_deref(), &sftp)
                .await?;
            self.check_policy(&Action::SftpChmod {
                remote: resolved_remote.clone(),
                mode: format!("{mode:o}"),
            })?;
            sftp.chmod(&resolved_remote, mode).await
        }
        .await;

        let _ = sftp.close().await;
        result
    }

    // ── Phase 5-A：SFTP 目录递归传输 ──────────────────────────────

    /// SFTP 递归传输目录（Phase 5-A）。
    ///
    /// 复用 `sftp_transfer` 的 session 获取 + path policy 校验模式，
    /// 调用 `SftpProvider::upload_dir` 或 `download_dir`。
    /// 返回 [`DirTransferReport`]：传输文件数 + 被跳过的条目（symlink /
    /// 非普通条目 / 本地文件名不安全，含原因），供 MCP 工具上报给 Agent。
    pub async fn sftp_transfer_dir(
        &self,
        session_id: &str,
        direction: TransferDirection,
        local_path: PathBuf,
        remote_path: String,
    ) -> Result<DirTransferReport, TermError> {
        self.check_policy(&Action::SftpTransfer {
            direction,
            local: local_path.to_string_lossy().into_owned(),
            remote: remote_path.clone(),
        })?;
        let session = self.get_session(session_id)?;
        self.path_policy.check_local(local_path.as_path())?;

        let sftp = self.open_sftp_for_session(session_id).await?;
        session.touch_last_activity();
        tracing::info!(
            session = %session_id,
            direction = direction.as_str(),
            local = ?local_path,
            remote = %remote_path,
            "sftp_transfer_dir: starting"
        );

        let result = async {
            let roots = self.remote_roots_for(session_id);
            match direction {
                TransferDirection::Upload => {
                    let resolved_remote = self
                        .path_policy
                        .check_remote_access(
                            &remote_path,
                            RemoteOperation::Create,
                            roots.as_deref(),
                            &sftp,
                        )
                        .await?;
                    self.check_policy(&Action::SftpTransfer {
                        direction,
                        local: local_path.to_string_lossy().into_owned(),
                        remote: resolved_remote.clone(),
                    })?;
                    sftp.upload_dir(local_path.as_path(), &resolved_remote).await
                }
                TransferDirection::Download => {
                    let resolved_remote = self
                        .path_policy
                        .check_remote_access(
                            &remote_path,
                            RemoteOperation::Read,
                            roots.as_deref(),
                            &sftp,
                        )
                        .await?;
                    sftp.download_dir(&resolved_remote, local_path.as_path()).await
                }
            }
        }
        .await;

        let _ = sftp.close().await;
        result
    }

    // ── Phase 5-B：远端环境检测 ───────────────────────────────────

    /// 检测远端环境（OS / shell / PATH / 已装工具，Phase 5-B；同时支持 standard 与 persistent 会话，O3）。
    ///
    /// 使用 POSIX `sh -lc`（兼容 fish/csh/tcsh 登录 shell 并加载用户 PATH）+ 内建 `command -v`
    /// （兼容 Debian 12+/RHEL 9/Alpine 等无 `which` 的精简发行版）。
    pub async fn detect_remote_env(&self, session_id: &str) -> Result<RemoteEnvInfo, TermError> {
        let session = self.get_session(session_id)?;
        session.touch_last_activity();

        tracing::info!(session = %session_id, "detect_remote_env: starting");

        let probe = concat!(
            r#"sh -lc '"#,
            r#"echo "__ENV_START__"; "#,
            r#"echo "OS=$(uname -a 2>/dev/null)"; "#,
            r#"echo "SHELL=$SHELL"; "#,
            r#"echo "PATH=$PATH"; "#,
            r#"for cmd in python python3 node npm rustc cargo go docker git; do "#,
            r#"p=$(command -v "$cmd" 2>/dev/null || true); "#,
            r#"if [ -n "$p" ]; then echo "TOOL:$cmd:$p"; "#,
            r#"else echo "TOOL:$cmd:"; fi; "#,
            r#"done; "#,
            r#"echo "__ENV_END__""#,
            r#"'"#,
        );

        let handle = session.handle();
        let output = if let Some(ssh_handle) = handle.as_any().downcast_ref::<SshTerminalHandle>() {
            ssh_handle.exec(probe).await?
        } else if handle.as_any().downcast_ref::<PersistentTerminalHandle>().is_some() {
            let persistent_provider = self
                .provider
                .as_any()
                .downcast_ref::<PersistentProvider>()
                .ok_or_else(|| {
                    TermError::InvalidArgument(format!(
                        "session '{session_id}' does not support exec (no SSH provider)"
                    ))
                })?;
            let host = sshconfig::resolve(session.host()).await?;
            persistent_provider.ssh().exec(&host, probe).await?
        } else {
            return Err(TermError::InvalidArgument(format!(
                "session '{session_id}' does not support exec (non-SSH handle)"
            )));
        };

        let info = parse_remote_env(&output)?;
        tracing::info!(
            session = %session_id,
            tools_count = info.tools.len(),
            "detect_remote_env: complete"
        );
        Ok(info)
    }

    /// 列出所有 Session 摘要。
    pub fn list_sessions(&self) -> Vec<SessionSummary> {
        self.sessions.iter().map(|r| r.value().summary()).collect()
    }

    /// 设置 session 审批模式（ADR-0018，仅 Control IPC 调用）。
    ///
    /// Agent 不可直接调用——通过 Local Control IPC 由用户经 CLI/GUI 操作。
    pub fn set_approval_mode(&self, session_id: &str, mode: ApprovalMode) -> Result<(), TermError> {
        let session = self.get_session(session_id)?;
        session.set_approval_mode(mode);
        Ok(())
    }

    /// 返回 session 的 timeline 事件（最近 limit 条，Phase 4-A）。
    ///
    /// 用于排障和 AI 上下文：结构化展示"发了什么命令→返回什么输出→发了什么控制键"。
    /// `limit=None` 返回全部（受 timeline 环形淘汰上限约束，默认 1000 条）。
    pub fn get_session_timeline(
        &self,
        session_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<TimelineEvent>, TermError> {
        let session = self.get_session(session_id)?;
        Ok(session.timeline().events(limit))
    }

    // ── Phase 3-B：跨 MCP 重启重连 ────────────────────────────────

    /// 列出远端 daemon 上的所有 session（含 detached 的）。
    ///
    /// 用于跨 MCP 重启后发现之前创建的 persistent session。
    /// 需要底层 provider 为 PersistentProvider。
    pub async fn list_remote_sessions(
        &self,
        host_alias: &HostName,
    ) -> Result<Vec<SessionInfo>, TermError> {
        let host = sshconfig::resolve(host_alias).await?;
        let provider = self
            .provider
            .as_any()
            .downcast_ref::<PersistentProvider>()
            .ok_or_else(|| {
                TermError::InvalidArgument(
                    "list_remote_sessions requires persistent provider".into(),
                )
            })?;
        provider.list_remote_sessions(&host).await
    }

    /// attach 到远端已有 session，返回新的 client session_id。
    ///
    /// 用于跨 MCP 重启后重连到之前创建（可能已 detached）的 persistent session。
    /// 需要底层 provider 为 PersistentProvider。
    pub async fn attach_remote_session(
        &self,
        host_alias: &HostName,
        remote_session_id: &str,
        _name: Option<String>,
    ) -> Result<SessionId, TermError> {
        // Phase 4-B：tracing（info 级别，低频重要操作）
        tracing::info!(host = %host_alias, remote_session_id, "attach_remote_session");
        let host = sshconfig::resolve(host_alias).await?;
        let provider = self
            .provider
            .as_any()
            .downcast_ref::<PersistentProvider>()
            .ok_or_else(|| {
                TermError::InvalidArgument(
                    "attach_remote_session requires persistent provider".into(),
                )
            })?;

        let handle = provider
            .attach_remote_session(&host, remote_session_id)
            .await?;

        let id = self.next_session_id();
        let session = Arc::new(Session::new(
            id.clone(),
            host.name.clone(),
            PtySize::default(),
            handle,
        ));
        self.sessions.insert(id.clone(), session);
        tracing::info!(
            session = %id,
            remote_session_id,
            host = %host.name,
            "attach_remote_session: ready"
        );
        Ok(id)
    }

    /// detach session（远端 PTY 保活，本地释放连接，供后续 attach 重连）。
    ///
    /// 仅 persistent session 支持 detach；非 persistent handle 返回 InvalidArgument。
    /// 成功后 session 从本地 map 移除，远端 session 转 Detached。
    ///
    /// 失败语义（P1-8）——**先校验 / detach 成功，才从 map 移除**：
    /// - session 不存在 → `SESSION_NOT_FOUND`
    /// - 非 persistent handle → `INVALID_ARGUMENT`，session **保留**在 map
    ///   （可改走 close_session 或继续其他操作）
    /// - `detach()` 远端网络调用失败 → 错误向上传播，session **保留**在 map
    ///   （远端可能仍处于 Attached 状态；调用方可重试 detach，或显式
    ///   close_session 放弃远端）
    ///
    /// 旧实现先 `remove` 再 downcast 校验：校验失败时 session 已从 map 消失，
    /// 最后一个 Arc drop → read task abort / 连接释放 → 远端 shell 被终止，
    /// 且后续所有调用 SESSION_NOT_FOUND。现改为 get → 校验 → detach → remove。
    pub async fn detach_session(&self, session_id: &str) -> Result<(), TermError> {
        // Phase 4-B：tracing（info 级别，低频重要操作）
        tracing::info!(session = %session_id, "detach_session");
        // 1. get（非 remove）：校验失败时 session 不应从 map 消失
        let session = self.get_session(session_id)?;

        // 2. 校验 handle 为 persistent
        let handle = session.handle();
        let persistent = handle
            .as_any()
            .downcast_ref::<PersistentTerminalHandle>()
            .ok_or_else(|| {
                TermError::InvalidArgument(
                    "session does not support detach (non-persistent handle)".into(),
                )
            })?;

        // 3. 远端 detach（网络调用）：失败 → session 保留在 map，错误向上传播
        persistent.detach().await?;

        // 4. 全部成功才移除：session drop 时 read_task 被 abort，
        //    handle drop 时 daemon 连接关闭
        self.sessions.remove(session_id);
        tracing::info!(session = %session_id, "detach_session: detached, remote PTY kept alive");
        Ok(())
    }

    // ── agentd 升级路径：远端 daemon 重启 ──────────────────────────

    /// 重启远端 daemon（restart_remote_daemon 工具后端）。
    ///
    /// 流程：ssh -G 解析 → 确保 runtime 就绪（Missing / NeedsUpgrade → 部署）→
    /// 停止运行中的 daemon（pid 文件 + comm 校验，绝不盲杀）→ bootstrap 全新
    /// daemon → hello 握手验证版本。
    ///
    /// 杀 daemon 会使本 MCP 进程内连到该 daemon 的所有 session 失效（read task
    /// 收到 channel EOF → session 转 Lost），这是升级语义本身；工具描述已向
    /// Agent 声明。需要底层 provider 为 PersistentProvider。
    pub async fn restart_remote_daemon(
        &self,
        host_alias: &HostName,
    ) -> Result<RemoteDaemonRestartReport, TermError> {
        // 低频、破坏性操作：info 级别 tracing
        tracing::info!(host = %host_alias, "restart_remote_daemon");
        let host = sshconfig::resolve(host_alias).await?;
        let provider = self
            .provider
            .as_any()
            .downcast_ref::<PersistentProvider>()
            .ok_or_else(|| {
                TermError::InvalidArgument(
                    "restart_remote_daemon requires persistent provider".into(),
                )
            })?;
        provider.restart_remote_daemon(&host).await
    }

    // ── Phase 6-A：断线感知 + 手动重连 ────────────────────────────

    /// 查询 session 当前状态（ADR-0010）。
    ///
    /// 供 Agent 通过 read_output 返回的 `session_state` 字段外的独立查询。
    /// 返回小写字符串：`ready` / `closing` / `closed` / `lost`。
    pub fn session_state(&self, session_id: &str) -> Result<String, TermError> {
        let session = self.get_session(session_id)?;
        Ok(format!("{:?}", session.state()).to_lowercase())
    }

    /// 重连 Lost session（ADR-0010）。
    ///
    /// 流程：
    /// 1. 取出旧 session，检查 state == Lost
    /// 2. 记录 host + pty_size
    /// 3. close 旧 session（清理 handle + read task）
    /// 4. provider.open() 新建 handle
    /// 5. 新建 Session（新 buffer），复用旧 session_id
    /// 6. DashMap.insert 替换
    ///
    /// **约束**：
    /// - 仅交互式 session（persistent=false）支持重连
    /// - buffer 历史不保留（从新开始）
    /// - 不恢复 shell 状态（cwd/env/history）
    /// - 重连失败后旧 session 已 close，需 open_session 新建
    pub async fn reconnect_session(&self, session_id: &str) -> Result<ReconnectResult, TermError> {
        tracing::info!(session = %session_id, "reconnect_session: starting");

        // 1. 取出旧 session
        let old_session = self.get_session(session_id)?;

        // 2. 拒绝 persistent 会话（不静默降级为 standard，引导走 list_remote_sessions + attach_remote_session，C4）
        if old_session
            .handle()
            .as_any()
            .downcast_ref::<PersistentTerminalHandle>()
            .is_some()
        {
            return Err(TermError::InvalidArgument(format!(
                "session '{session_id}' is a persistent session; use list_remote_sessions + \
                 attach_remote_session instead of reconnect_session"
            )));
        }

        // 3. 检查 state（仅 Lost 允许重连）
        let current_state = old_session.state();
        if current_state != crate::domain::session::SessionState::Lost {
            tracing::info!(
                session = %session_id,
                state = ?current_state,
                "reconnect_session: not lost, skipping"
            );
            return Ok(ReconnectResult::NotLost {
                session_id: session_id.to_string(),
                current_state: format!("{:?}", current_state).to_lowercase(),
            });
        }

        // 4. 防并发重连同一 session_id 泄漏连接（RAII 清理守卫）
        struct ReconnectGuard<'a> {
            set: &'a Mutex<std::collections::HashSet<String>>,
            id: String,
        }
        impl Drop for ReconnectGuard<'_> {
            fn drop(&mut self) {
                self.set.lock().remove(&self.id);
            }
        }
        {
            let mut set = self.reconnecting.lock();
            if !set.insert(session_id.to_string()) {
                return Ok(ReconnectResult::Failed {
                    session_id: session_id.to_string(),
                    reason: "reconnect already in progress for this session".into(),
                });
            }
        }
        let _reconnect_guard = ReconnectGuard {
            set: &self.reconnecting,
            id: session_id.to_string(),
        };

        let host_name = old_session.host().to_string();
        let pty_size = old_session.pty_size();
        let old_name = old_session.name().map(str::to_string);
        let session_id_owned = session_id.to_string();

        // 5. 先解析 ssh config + 遵守 auth=password 策略 + 建立新连接，
        //    成功后再关闭并替换旧 session（瞬时失败时旧 session 仍保留 Lost 可重试，C4）
        let mut host = match sshconfig::resolve(&host_name).await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(
                    session = %session_id,
                    error = %e,
                    "reconnect_session: ssh config resolve failed"
                );
                return Ok(ReconnectResult::Failed {
                    session_id: session_id_owned,
                    reason: format!("ssh config resolve: {e}"),
                });
            }
        };

        let auth_mode = self.resolve_auth_mode(&host_name);
        let password_secret = if auth_mode == AuthMode::Password {
            match self.request_password(&host).await {
                Ok(cred) => {
                    if let Some(u) = cred.user {
                        host.user = u;
                    }
                    Some(cred.secret)
                }
                Err(e) => {
                    return Ok(ReconnectResult::Failed {
                        session_id: session_id_owned,
                        reason: format!("{e}"),
                    });
                }
            }
        } else {
            None
        };

        let handle = match self
            .provider
            .open(OpenTerminalRequest {
                host: host.clone(),
                pty_size,
                persistent: false,
                name: old_name.clone(),
                password: password_secret,
            })
            .await
        {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(
                    session = %session_id,
                    error = %e,
                    "reconnect_session: provider.open failed"
                );
                return Ok(ReconnectResult::Failed {
                    session_id: session_id_owned,
                    reason: format!("{e}"),
                });
            }
        };

        // 6. 新连接就绪后再关闭旧 session 并替换 DashMap entry
        if let Err(e) = old_session.close().await {
            tracing::warn!(
                session = %session_id,
                error = %e,
                "reconnect_session: old session close failed (continuing)"
            );
        }

        let new_session = Arc::new(Session::with_name(
            session_id_owned.clone(),
            host.name.clone(),
            old_name,
            pty_size,
            handle,
        ));
        self.sessions.insert(session_id_owned.clone(), new_session);

        tracing::info!(
            session = %session_id,
            host = %host.name,
            "reconnect_session: reconnected"
        );

        Ok(ReconnectResult::Reconnected {
            session_id: session_id_owned,
            host: host.name,
            cwd_restored: false,
        })
    }

    // ── 内部辅助 ──────────────────────────────────────────────────

    /// 打开 SFTP channel（同时支持 standard SSH 会话与 persistent 会话，O3）。
    ///
    /// 返回 `SftpLease`（Deref 到 `SftpProvider`），并在 drop 时自动释放按需建立的临时 SSH 连接。
    async fn open_sftp_for_session(
        &self,
        session_id: &str,
    ) -> Result<SftpLease, TermError> {
        let session = self.get_session(session_id)?;
        let handle = session.handle();
        if let Some(ssh_handle) = handle.as_any().downcast_ref::<SshTerminalHandle>() {
            let sftp = ssh_handle.open_sftp_provider().await?;
            return Ok(SftpLease { sftp, _conn: None });
        }
        if handle
            .as_any()
            .downcast_ref::<PersistentTerminalHandle>()
            .is_some()
        {
            let persistent_provider = self
                .provider
                .as_any()
                .downcast_ref::<PersistentProvider>()
                .ok_or_else(|| {
                    TermError::InvalidArgument(format!(
                        "session '{session_id}' does not support SFTP (no SSH provider)"
                    ))
                })?;
            let host = sshconfig::resolve(session.host()).await?;
            let (sftp, conn) = persistent_provider.ssh().open_sftp_session(&host).await?;
            return Ok(SftpLease {
                sftp,
                _conn: Some(conn),
            });
        }
        Err(TermError::InvalidArgument(format!(
            "session '{session_id}' does not support SFTP (non-SSH handle)"
        )))
    }

    fn get_session(&self, id: &str) -> Result<Arc<Session>, TermError> {
        self.sessions
            .get(id)
            .map(|r| r.value().clone())
            .ok_or_else(|| TermError::SessionNotFound(id.to_string()))
    }

    fn next_session_id(&self) -> SessionId {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("sess_{n}")
    }

    /// 当 send_input / read_output / send_control 返回 SessionClosed 时，
    /// 若 session 状态为 Closed，从 map 移除防泄漏。
    ///
    /// **ADR-0010 修正**：Lost session 不在此移除——保留供 `reconnect_session`
    /// 恢复。Lost session 的兜底清理由 idleReaper（30min 超时）负责。
    /// 仅 Closed（已显式关闭，不可恢复）立即移除。
    fn cleanup_detached_session(&self, session_id: &str, session: &Arc<Session>) {
        if session.state().is_closed() {
            tracing::warn!(
                session = %session_id,
                state = ?session.state(),
                "session closed, removing from map"
            );
            self.sessions.remove(session_id);
        }
    }

    /// MCP server 退出时的优雅清理（L2）：
    /// - Persistent 会话：调 `detach()` 保留远端 PTY，并释放本地 SSH proxy 连接
    /// - Standard 会话：调 `close()` 干净断开远端 SSH/跳板机连接
    /// 整体受 3 秒上限保护，避免某个半开连接拖慢进程退出。
    pub async fn shutdown(&self) {
        if let Some(task) = self.idle_reaper_task.lock().take() {
            task.abort();
        }
        let ids: Vec<String> = self.sessions.iter().map(|e| e.key().clone()).collect();
        if ids.is_empty() {
            return;
        }
        tracing::info!(count = ids.len(), "SessionManager: shutting down active sessions");
        let work = async {
            for id in ids {
                if let Some((_, sess)) = self.sessions.remove(&id) {
                    if let Some(persistent) =
                        sess.handle().as_any().downcast_ref::<PersistentTerminalHandle>()
                    {
                        let _ = persistent.detach().await;
                    } else {
                        let _ = sess.close().await;
                    }
                }
            }
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), work).await;
    }

    /// Phase 2：调用 Policy 链拦截动作（PLAN.md §8）。
    ///
    /// - Allow → Ok(())
    /// - Deny → Err(PolicyDenied)
    /// - Confirm → Err(PolicyNeedsConfirm)（Phase 2 MVP 等同 Deny）
    ///
    /// ADR-0018：仅 `SendInput` 检查 session approval_mode。
    /// Unrestricted 跳过 confirm 类 guardrail，但 hard deny（blocklist）永远生效。
    /// SFTP 操作有独立 PathPolicy 安全层，不参与 approval_mode 短路。
    fn check_policy(&self, action: &Action) -> Result<(), TermError> {
        // ADR-0018：仅 SendInput 检查 session approval_mode
        // SFTP 操作有独立 PathPolicy 安全层，不参与 approval_mode 短路
        let approval = if let Action::SendInput { session_id, .. } = action {
            self.sessions
                .get(session_id.as_str())
                .map(|s| s.approval_mode())
                .unwrap_or(ApprovalMode::Standard)
        } else {
            ApprovalMode::Standard
        };

        // authorize_with_approval 保证：Deny 永远生效（blocklist），
        // unrestricted 只跳过 confirm 类 guardrail
        let decision = self.policy.authorize_with_approval(action, approval);
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny => Err(TermError::PolicyDenied(policy_reason(action, "blocked"))),
            Decision::Confirm => Err(TermError::PolicyNeedsConfirm(policy_reason(
                action,
                "needs confirmation",
            ))),
        }
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        // 兜底：drop 时若 idleReaper task 还在，abort 掉防泄漏
        if let Some(task) = self.idle_reaper_task.lock().take() {
            task.abort();
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// idleReaper（§7.4 Phase 1）
// ───────────────────────────────────────────────────────────────────────────

/// idleReaper 循环：每 `IDLE_REAPER_INTERVAL_SECS` 秒扫描所有 session，
/// 关闭空闲超 `IDLE_TIMEOUT_SECS` 秒的 session。
///
/// 关键：**先释放锁再 Close**（借鉴 pty-mcp session.go 避免死锁）。
/// 实现：DashMap::iter 持读锁收集 idle id → 释放锁 → 逐个 remove（写锁瞬间）→ close（无锁）。
async fn idle_reaper_loop(sessions: Arc<DashMap<SessionId, Arc<Session>>>) {
    loop {
        tokio::time::sleep(Duration::from_secs(IDLE_REAPER_INTERVAL_SECS)).await;
        reap_idle(&sessions, IDLE_TIMEOUT_SECS).await;
    }
}

/// 扫描并关闭空闲超时的 session（可单独调用供测试）。
///
/// 流程（"先释放锁再 Close"）：
/// 1. iter 收集 idle session id（持读锁，仅克隆 id）
/// 2. 释放读锁
/// 3. 对每个 id：再次检查 is_idle（防止收集期间变活跃）→ remove（写锁瞬间）→ close（无锁）
pub async fn reap_idle(sessions: &DashMap<SessionId, Arc<Session>>, idle_timeout_secs: u64) {
    // 1. 收集 idle session id（读锁在 Ref 生命周期内持有，collect 后释放）
    let idle_ids: Vec<SessionId> = sessions
        .iter()
        .filter(|entry| entry.value().is_idle(idle_timeout_secs))
        .map(|entry| entry.key().clone())
        .collect();

    // 2. 逐个 remove + close（不持读锁，避免死锁）
    for id in idle_ids {
        // 再次检查（可能在收集期间变活跃了）
        let to_close = sessions
            .get(&id)
            .map_or(false, |s| s.is_idle(idle_timeout_secs));
        if !to_close {
            continue;
        }
        // remove 取出 Arc clone（写锁瞬间释放），再无锁调 close
        if let Some((_, session)) = sessions.remove(&id) {
            tracing::info!(session = %id, "idle_reaper: 关闭空闲超时 session");
            let _ = session.close().await;
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Phase 2：递归删除目录树 + Policy reason 辅助
// ───────────────────────────────────────────────────────────────────────────

/// 递归删除远端目录树（Phase 2，sftp_remove recursive=true 用）。
///
/// 流程：list_dir → 对每个条目：目录则递归，文件则 remove → 最后 rmdir 空目录。
/// 深度限制 `MAX_DEPTH` 防止 symlink 环导致无限递归。
async fn sftp_remove_recursive(
    sftp: &crate::infrastructure::sftp::SftpProvider,
    remote: &str,
    depth: usize,
) -> Result<(), TermError> {
    const MAX_DEPTH: usize = 20;
    if depth > MAX_DEPTH {
        return Err(TermError::InvalidArgument(format!(
            "sftp recursive remove exceeded max depth {MAX_DEPTH} at '{remote}' \
             (possible symlink loop)"
        )));
    }

    let entries = sftp.list_dir(remote).await?;
    for entry in entries {
        let child_path = if remote.ends_with('/') {
            format!("{}{}", remote, entry.name)
        } else {
            format!("{}/{}", remote, entry.name)
        };
        // 递归删除子项硬安全校验（防止递归删 `~/.ssh` 绕过 `authorized_keys` 硬禁，H-3）
        if let Some(reason) = crate::application::path_policy::hard_safety_deny(
            &child_path,
            RemoteOperation::Delete,
        ) {
            return Err(TermError::RemotePathNotAllowed(format!(
                "{reason}（recursive delete child: '{child_path}'）"
            )));
        }
        if entry.is_dir {
            Box::pin(sftp_remove_recursive(sftp, &child_path, depth + 1)).await?;
        } else {
            sftp.remove(&child_path).await?;
        }
    }
    sftp.rmdir(remote).await
}

/// SFTP 会话租约：对 standard 会话复用既有 SSH 连接；对 persistent 会话按需持有独立 SSH 连接。
struct SftpLease {
    sftp: crate::infrastructure::sftp::SftpProvider,
    _conn: Option<crate::infrastructure::ssh::ConnectResult>,
}

impl std::ops::Deref for SftpLease {
    type Target = crate::infrastructure::sftp::SftpProvider;
    fn deref(&self) -> &Self::Target {
        &self.sftp
    }
}

#[async_trait::async_trait]
impl crate::domain::provider::SftpCanonicalize for SftpLease {
    async fn canonicalize(&self, path: &str) -> Result<String, TermError> {
        self.sftp.canonicalize(path).await
    }

    async fn home(&self) -> Option<String> {
        self.sftp.home().await
    }
}

/// 从 Action + 状态描述构造 Policy 拒绝/需确认的原因字符串。
///
/// ADR-0018：`needs confirmation` 文案附可操作建议，引导用户走 sudo -n 放行
/// 或 session approve 授权（而非盲目重试）。
fn policy_reason(action: &Action, status: &str) -> String {
    match action {
        Action::SendInput { data, .. } => {
            let snippet = data
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            let snippet: String = if snippet.chars().count() > 80 {
                format!("{}...", snippet.chars().take(77).collect::<String>())
            } else {
                snippet.to_string()
            };
            if status == "needs confirmation" {
                format!(
                    "command needs confirmation: {snippet}\n\n\
                     TermBridge cannot auto-confirm in current mode.\n\
                     Options:\n\
                     1. Use `sudo -n` for non-interactive sudo (auto-passthrough)\n\
                     2. Ask the user to approve unrestricted session via `termbridge session approve <session_id>` (or `npx -y -p @summerxzp/termbridge-mcp termbridge session approve <session_id>` if installed via npx)\n\
                     3. Execute the command manually in the target terminal"
                )
            } else {
                format!("command {status}: {snippet}")
            }
        }
        Action::SftpTransfer {
            direction, remote, ..
        } => {
            format!("sftp {} {status}: {remote}", direction.as_str())
        }
        Action::SftpRemove { remote, recursive } => {
            format!(
                "sftp remove{} {status}: {remote}",
                if *recursive { " (recursive)" } else { "" }
            )
        }
        Action::SftpChmod { remote, mode } => {
            format!("sftp chmod {mode} {status}: {remote}")
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Phase 5-B：远端环境探测输出解析
// ───────────────────────────────────────────────────────────────────────────

/// 解析 `detect_remote_env` 探测命令的 stdout 输出为 `RemoteEnvInfo`。
///
/// 探测命令输出格式（由 `__ENV_START__` / `__ENV_END__` 标记包裹）：
/// ```text
/// __ENV_START__
/// Linux host 5.15.0-91-generic ... (uname -a)
/// SHELL=/bin/bash
/// PATH=/usr/local/sbin:...
/// TOOL:python:/usr/bin/python3
/// TOOL:node:
/// __ENV_END__
/// ```
fn parse_remote_env(output: &str) -> Result<RemoteEnvInfo, TermError> {
    const START_MARKER: &str = "__ENV_START__";
    const END_MARKER: &str = "__ENV_END__";

    let start = output.find(START_MARKER).ok_or_else(|| {
        TermError::ChannelError("detect_remote_env: start marker not found".into())
    })?;
    let end_rel = output[start..]
        .find(END_MARKER)
        .ok_or_else(|| TermError::ChannelError("detect_remote_env: end marker not found".into()))?;
    let body_start = start + START_MARKER.len();
    let body_end = start + end_rel;
    let body = &output[body_start..body_end];

    let mut os = String::new();
    let mut shell = String::new();
    let mut path = String::new();
    let mut tools = Vec::new();
    let mut first_untagged_seen = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(val) = line.strip_prefix("OS=") {
            os = val.to_string();
        } else if let Some(val) = line.strip_prefix("SHELL=") {
            shell = val.to_string();
        } else if let Some(val) = line.strip_prefix("PATH=") {
            path = val.to_string();
        } else if let Some(rest) = line.strip_prefix("TOOL:") {
            if let Some((name, tool_path)) = rest.split_once(':') {
                let installed = !tool_path.is_empty();
                tools.push(ToolInfo {
                    name: name.to_string(),
                    path: tool_path.to_string(),
                    installed,
                });
            }
        } else if !first_untagged_seen && os.is_empty() {
            // 向后兼容旧格式（无 OS= 前缀的裸 uname -a 首行）
            os = line.to_string();
            first_untagged_seen = true;
        }
    }

    Ok(RemoteEnvInfo {
        os,
        shell,
        path,
        tools,
    })
}

// ───────────────────────────────────────────────────────────────────────────
// Phase 4-B：tracing 辅助
// ───────────────────────────────────────────────────────────────────────────

/// 将输入字节按 UTF-8 lossy 转字符串，截断到 `max_chars` 字符并转义换行，
/// 供 send_input 的 debug tracing 使用（防止日志爆炸）。
fn truncate_for_log(data: &[u8], max_chars: usize) -> String {
    let s = String::from_utf8_lossy(data);
    let mut out: String = if s.chars().count() > max_chars {
        let mut t: String = s.chars().take(max_chars).collect();
        t.push_str("...");
        t
    } else {
        s.into_owned()
    };
    out = out.replace('\n', "\\n").replace('\r', "\\r");
    out
}

/// 从 ReadOutputParams 提取模式名（与 OutputEngine 优先级一致：
/// since_cursor > tail_lines > wait_for > 默认 settle）。
fn read_mode_name(params: &ReadOutputParams) -> &'static str {
    if params.since_cursor.is_some() {
        "since_cursor"
    } else if params.tail_lines.is_some() {
        "tail"
    } else if params.wait_for.is_some() {
        "wait_for"
    } else {
        "settle"
    }
}

// ───────────────────────────────────────────────────────────────────────────
// ControlHandler impl（ADR-0018，Control IPC 业务逻辑）
// ───────────────────────────────────────────────────────────────────────────

impl crate::transport::control::ControlHandler for SessionManager {
    fn list_sessions(&self) -> Vec<crate::transport::control::SessionControlInfo> {
        // 注：trait 与 inherent 方法同名，inherent 优先（trait 未 `use` 进作用域）。
        // 这里调用 inherent `list_sessions` 返回 Vec<SessionSummary>，再转换。
        self.list_sessions()
            .into_iter()
            .map(|s| crate::transport::control::SessionControlInfo {
                id: s.id,
                host: s.host,
                state: format!("{:?}", s.state).to_lowercase(),
                approval_mode: s.approval_mode.as_str().to_string(),
            })
            .collect()
    }

    fn get_session(
        &self,
        session_id: &str,
    ) -> Option<crate::transport::control::SessionControlInfo> {
        self.sessions.get(session_id).map(|r| {
            let s = r.value();
            crate::transport::control::SessionControlInfo {
                id: s.id().to_string(),
                host: s.host().to_string(),
                state: format!("{:?}", s.state()).to_lowercase(),
                approval_mode: s.approval_mode().as_str().to_string(),
            }
        })
    }

    fn set_approval_mode(
        &self,
        session_id: &str,
        mode: &str,
    ) -> Result<(), crate::transport::control::ControlError> {
        let approval_mode = match mode {
            "standard" => ApprovalMode::Standard,
            "unrestricted" => ApprovalMode::Unrestricted,
            _ => {
                return Err(crate::transport::control::ControlError::new(
                    "INVALID_ARGUMENT",
                    format!(
                        "invalid mode '{}'; expected 'standard' or 'unrestricted'",
                        mode
                    ),
                ));
            }
        };
        self.set_approval_mode(session_id, approval_mode)
            .map_err(|e| {
                crate::transport::control::ControlError::new("SESSION_ERROR", e.to_string())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::host_policy::{HostPolicy, HostPolicyConfig};
    use crate::domain::credential::{
        CredentialError, CredentialProvider, PassphraseRequest, PasswordRequest, Secret,
    };
    use crate::domain::provider::{OpenTerminalRequest, TerminalHandle};
    use crate::domain::session::SessionState;
    use async_trait::async_trait;
    use bytes::Bytes;
    use parking_lot::Mutex as PLMutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 假 Provider：open 返回 FakeHandle（不真正连接 SSH）
    struct FakeProvider;

    #[async_trait]
    impl TerminalProvider for FakeProvider {
        async fn open(
            &self,
            request: OpenTerminalRequest,
        ) -> Result<Arc<dyn TerminalHandle>, TermError> {
            let host = &request.host;
            tracing::info!(host = %host.name, "FakeProvider: open");
            Ok(Arc::new(FakeHandle {
                chunks: PLMutex::new(vec![Bytes::from_static(b"$ ")]),
            }) as Arc<dyn TerminalHandle>)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    struct FakeHandle {
        chunks: PLMutex<Vec<Bytes>>,
    }

    #[async_trait]
    impl TerminalHandle for FakeHandle {
        async fn read(&self) -> Result<Option<Bytes>, TermError> {
            Ok(self.chunks.lock().pop())
        }
        async fn write(&self, _data: &[u8]) -> Result<(), TermError> {
            Ok(())
        }
        async fn send_control(&self, _c: ControlKey) -> Result<(), TermError> {
            Ok(())
        }
        async fn resize(&self, _size: PtySize) -> Result<(), TermError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), TermError> {
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// 当前 Unix 时间戳（秒）。
    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    // 注意：open_session 依赖 sshconfig::resolve（调 `ssh -G` 子进程），
    // 这需要真实 ssh 环境。这里只测不依赖 SSH 的逻辑。

    // ── ADR-0017：resolve_session_mode / resolve_auth_mode / 组合校验 / 密码 ──

    /// 构造带 host policy 的 SessionManager（测试辅助）。
    /// SessionManager 构造会 spawn idleReaper task，需在 tokio runtime 中调用。
    fn mgr_with_policy(policy: &str) -> SessionManager {
        let mut config = HostPolicyConfig::default();
        config.hosts.insert(
            policy.to_string(),
            HostPolicy {
                auth: None,
                session: Some(SessionMode::Persistent),
                ..Default::default()
            },
        );
        SessionManager::with_host_policy(
            Arc::new(FakeProvider) as Arc<dyn TerminalProvider>,
            HostPolicyResolver::with_config(config),
            Arc::new(NoopCredentialProvider),
        )
    }

    /// 最小 Host 构造（password 测试辅助，不真正连接）。
    fn test_host() -> Host {
        Host {
            name: "prod".into(),
            hostname: "192.0.2.1".into(),
            user: "root".into(),
            port: 22,
            identity_files: vec![],
            proxy_jump: None,
            user_known_hosts_files: vec![],
            strict_host_key_checking: "yes".into(),
            identities_only: false,
            identity_agent: None,
        }
    }

    /// 假 CredentialProvider：按编程结果响应。
    /// Secret 不可 Clone（ADR-0005），每次调用构造新值。
    /// `Ok` 变体可携带对话框编辑后的用户名（None = 模拟旧 helper 未回传）。
    #[derive(Clone)]
    enum FakeResponse {
        Ok(Option<String>),
        Cancelled,
        HelperFailed(String),
        Unsupported(String),
        Timeout(u64),
    }

    struct FakeCredentialProvider {
        response: PLMutex<FakeResponse>,
    }

    #[async_trait]
    impl CredentialProvider for FakeCredentialProvider {
        async fn request_password(
            &self,
            _request: PasswordRequest,
        ) -> Result<PasswordCredential, CredentialError> {
            match self.response.lock().clone() {
                FakeResponse::Ok(user) => Ok(PasswordCredential {
                    user,
                    secret: Secret::new("fake-password".into()),
                }),
                FakeResponse::Cancelled => Err(CredentialError::Cancelled),
                FakeResponse::HelperFailed(msg) => Err(CredentialError::HelperFailed(msg)),
                FakeResponse::Unsupported(msg) => Err(CredentialError::Unsupported(msg)),
                FakeResponse::Timeout(secs) => Err(CredentialError::Timeout(secs)),
            }
        }

        async fn request_passphrase(
            &self,
            _request: PassphraseRequest,
        ) -> Result<Secret, CredentialError> {
            Err(CredentialError::Unsupported("fake".into()))
        }
    }

    fn mgr_with_credentials(response: FakeResponse) -> SessionManager {
        SessionManager::with_host_policy(
            Arc::new(FakeProvider) as Arc<dyn TerminalProvider>,
            HostPolicyResolver::empty(),
            Arc::new(FakeCredentialProvider {
                response: PLMutex::new(response),
            }),
        )
    }

    #[tokio::test]
    async fn resolve_session_mode_no_config_defaults_standard() {
        // 无 hosts.toml（empty resolver）→ system default = standard（false）
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        assert_eq!(
            mgr.resolve_session_mode("prod", None),
            SessionMode::Standard
        );
        assert_eq!(
            mgr.resolve_session_mode("prod", Some(false)),
            SessionMode::Standard
        );
        assert_eq!(
            mgr.resolve_session_mode("prod", Some(true)),
            SessionMode::Persistent
        );
    }

    #[tokio::test]
    async fn resolve_session_mode_host_policy_persistent_without_explicit() {
        // 配 session=persistent 的 host，不传 persistent → persistent
        let mgr = mgr_with_policy("prod");
        assert_eq!(
            mgr.resolve_session_mode("prod", None),
            SessionMode::Persistent
        );
    }

    #[tokio::test]
    async fn resolve_session_mode_explicit_overrides_host_policy() {
        let mgr = mgr_with_policy("prod");

        // 显式 persistent=false 覆盖 host policy 的 persistent
        assert_eq!(
            mgr.resolve_session_mode("prod", Some(false)),
            SessionMode::Standard
        );
        // 显式 persistent=true 覆盖 host policy 的 standard
        let mut config = HostPolicyConfig::default();
        config.hosts.insert(
            "test".to_string(),
            HostPolicy {
                auth: None,
                session: Some(SessionMode::Standard),
                ..Default::default()
            },
        );
        let mgr2 = SessionManager::with_host_policy(
            Arc::new(FakeProvider) as Arc<dyn TerminalProvider>,
            HostPolicyResolver::with_config(config),
            Arc::new(NoopCredentialProvider),
        );
        assert_eq!(
            mgr2.resolve_session_mode("test", Some(true)),
            SessionMode::Persistent
        );
    }

    #[tokio::test]
    async fn resolve_session_mode_unknown_host_uses_system_default() {
        // 未配置的 host → system default = standard
        let mgr = mgr_with_policy("prod");
        assert_eq!(
            mgr.resolve_session_mode("unknown", None),
            SessionMode::Standard
        );
    }

    // ── ADR-0017：resolve_auth_mode ───────────────────────────────────

    #[tokio::test]
    async fn resolve_auth_mode_no_config_defaults_auto() {
        // 无 hosts.toml → system default = auto（等价 key-only）
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        assert_eq!(mgr.resolve_auth_mode("prod"), AuthMode::Auto);
    }

    #[tokio::test]
    async fn resolve_auth_mode_uses_host_policy() {
        let mut config = HostPolicyConfig::default();
        config.hosts.insert(
            "prod".into(),
            HostPolicy {
                auth: Some(AuthMode::Password),
                session: None,
                ..Default::default()
            },
        );
        let mgr = SessionManager::with_host_policy(
            Arc::new(FakeProvider) as Arc<dyn TerminalProvider>,
            HostPolicyResolver::with_config(config),
            Arc::new(NoopCredentialProvider),
        );

        assert_eq!(mgr.resolve_auth_mode("prod"), AuthMode::Password);
        // 未配置的 host → system default
        assert_eq!(mgr.resolve_auth_mode("unknown"), AuthMode::Auto);
    }

    // ── ADR-0017 §2.3：组合校验（password + persistent 不支持）────────

    #[test]
    fn validate_auth_session_combo_rejects_password_persistent() {
        let err = SessionManager::validate_auth_session_combo(
            AuthMode::Password,
            SessionMode::Persistent,
        )
        .unwrap_err();
        assert_eq!(err.code(), "INVALID_ARGUMENT");
        let msg = format!("{err}");
        assert!(msg.contains("auth=password with session=persistent"));
        // 附修复建议（两种可行配置）
        assert!(msg.contains("session=standard"));
        assert!(msg.contains("auth=key"));
    }

    #[test]
    fn validate_auth_session_combo_allows_valid_combinations() {
        // 其余三种主要路径全部放行（ADR-0017 §2.3）
        assert!(SessionManager::validate_auth_session_combo(
            AuthMode::Password,
            SessionMode::Standard
        )
        .is_ok());
        assert!(SessionManager::validate_auth_session_combo(
            AuthMode::Key,
            SessionMode::Persistent
        )
        .is_ok());
        assert!(
            SessionManager::validate_auth_session_combo(AuthMode::Key, SessionMode::Standard)
                .is_ok()
        );
        assert!(SessionManager::validate_auth_session_combo(
            AuthMode::Auto,
            SessionMode::Persistent
        )
        .is_ok());
    }

    // ── ADR-0017 §2.3：request_password 错误映射 ──────────────────────

    #[tokio::test]
    async fn request_password_returns_credential_on_ok() {
        // 对话框回传编辑后的用户名 → PasswordCredential 携带
        let mgr = mgr_with_credentials(FakeResponse::Ok(Some("alice".into())));
        let cred = mgr.request_password(&test_host()).await.unwrap();
        assert_eq!(cred.secret.reveal(), "fake-password");
        assert_eq!(cred.user.as_deref(), Some("alice"));
    }

    #[tokio::test]
    async fn request_password_old_helper_no_user() {
        // 旧 helper 未回传 user → None（调用方回退 host.user）
        let mgr = mgr_with_credentials(FakeResponse::Ok(None));
        let cred = mgr.request_password(&test_host()).await.unwrap();
        assert_eq!(cred.secret.reveal(), "fake-password");
        assert_eq!(cred.user, None);
    }

    #[tokio::test]
    async fn request_password_maps_cancelled_to_auth_failed() {
        // 用户取消 → AuthFailed（认证未发生，Agent 应提示用户重试）
        let mgr = mgr_with_credentials(FakeResponse::Cancelled);
        let err = mgr.request_password(&test_host()).await.unwrap_err();
        assert_eq!(err.code(), "AUTH_FAILED");
    }

    #[tokio::test]
    async fn request_password_maps_helper_failed_to_invalid_argument() {
        let mgr = mgr_with_credentials(FakeResponse::HelperFailed("helper crashed".into()));
        let err = mgr.request_password(&test_host()).await.unwrap_err();
        assert_eq!(err.code(), "INVALID_ARGUMENT");
        assert!(format!("{err}").contains("helper crashed"));
    }

    #[tokio::test]
    async fn request_password_maps_unsupported_to_invalid_argument() {
        let mgr = mgr_with_credentials(FakeResponse::Unsupported("no GUI".into()));
        let err = mgr.request_password(&test_host()).await.unwrap_err();
        assert_eq!(err.code(), "INVALID_ARGUMENT");
        assert!(format!("{err}").contains("no GUI"));
    }

    #[tokio::test]
    async fn request_password_maps_timeout_to_auth_failed() {
        // 超时（ADR-0019）：认证未发生 → AuthFailed（Agent 提示用户在场时重试）
        let mgr = mgr_with_credentials(FakeResponse::Timeout(300));
        let err = mgr.request_password(&test_host()).await.unwrap_err();
        assert_eq!(err.code(), "AUTH_FAILED");
        assert!(!err.retriable());
    }

    #[tokio::test]
    async fn session_not_found_errors() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr.send_input("nonexistent", b"ls\n").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");

        let err = mgr
            .read_output("nonexistent", ReadOutputParams::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");

        // close_session 不在此断言：幂等契约（P3-2）下不存在的 session 返回 Ok，
        // 见 close_session_unknown_id_is_idempotent_ok
    }

    #[tokio::test]
    async fn list_sessions_empty() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn next_session_id_is_unique() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let id1 = mgr.next_session_id();
        let id2 = mgr.next_session_id();
        assert_ne!(id1, id2);
        assert!(id1.starts_with("sess_"));
        assert!(id2.starts_with("sess_"));
    }

    /// Phase 1：sftp_transfer 在 session 不存在时返回 SESSION_NOT_FOUND。
    #[tokio::test]
    async fn sftp_transfer_session_not_found() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_transfer(
                "nonexistent",
                TransferDirection::Upload,
                PathBuf::from("/tmp/local.txt"),
                "/tmp/remote.txt".to_string(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");
    }

    // ── Phase 1：idleReaper 配置常量测试 ────────────────────────────

    #[test]
    fn idle_reaper_constants_have_expected_values() {
        // §7.4 Phase 1：30s tick + 1800s（30 分钟）idle timeout
        assert_eq!(IDLE_REAPER_INTERVAL_SECS, 30, "idleReaper 间隔应为 30 秒");
        assert_eq!(IDLE_TIMEOUT_SECS, 1800, "idle 超时应为 1800 秒（30 分钟）");
    }

    // ── Phase 1：idleReaper 逻辑测试 ────────────────────────────────

    /// 构造一个 FakeHandle（立即 EOF → Session 会变 Lost，但不影响 reaper 测试）。
    fn make_fake_session(id: &str) -> Arc<Session> {
        let handle = Arc::new(FakeHandle {
            chunks: PLMutex::new(vec![]), // 立即 EOF
        }) as Arc<dyn TerminalHandle>;
        Arc::new(Session::new(
            id.into(),
            "testhost".into(),
            PtySize::default(),
            handle,
        ))
    }

    #[tokio::test]
    async fn reap_idle_removes_idle_session() {
        let sessions: DashMap<SessionId, Arc<Session>> = DashMap::new();

        // 插入一个 session，设 last_activity 为 100 秒前
        let s = make_fake_session("sess_idle");
        s.set_last_activity_for_test(now_secs().saturating_sub(100));
        sessions.insert("sess_idle".into(), s);

        // 插入一个活跃 session
        let s2 = make_fake_session("sess_active");
        // s2 的 last_activity 默认为当前时间
        sessions.insert("sess_active".into(), s2);

        // 用 1 秒阈值 reap：sess_idle 应被关闭，sess_active 保留
        reap_idle(&sessions, 1).await;

        assert!(sessions.is_empty() == false, "应至少保留活跃 session");
        assert!(sessions.contains_key("sess_active"), "活跃 session 应保留");
        assert!(
            !sessions.contains_key("sess_idle"),
            "空闲 session 应被 reaper 移除"
        );
    }

    #[tokio::test]
    async fn reap_idle_skips_active_session() {
        let sessions: DashMap<SessionId, Arc<Session>> = DashMap::new();
        let s = make_fake_session("sess_fresh");
        sessions.insert("sess_fresh".into(), s);

        // 刚创建的 session 不应被 reap（即使 1 秒阈值也需 last_activity 在 1 秒前）
        // 为确保不误杀，先 sleep 50ms 再 reap with 100s threshold
        tokio::time::sleep(Duration::from_millis(50)).await;
        reap_idle(&sessions, 100).await;

        assert!(
            sessions.contains_key("sess_fresh"),
            "活跃 session 不应被 reap"
        );
    }

    #[tokio::test]
    async fn reap_idle_empty_map_noop() {
        let sessions: DashMap<SessionId, Arc<Session>> = DashMap::new();
        // 空 map，reap 不应 panic
        reap_idle(&sessions, 1).await;
        assert!(sessions.is_empty());
    }

    // ── Phase 1：DashMap 并发测试 ───────────────────────────────────

    #[tokio::test]
    async fn dashmap_concurrent_insert_remove_no_deadlock() {
        // 多线程并发 insert + remove，验证 DashMap 无死锁
        let sessions: Arc<DashMap<SessionId, Arc<Session>>> = Arc::new(DashMap::new());

        let mut handles = Vec::new();
        for t in 0..4 {
            let s = Arc::clone(&sessions);
            handles.push(tokio::spawn(async move {
                for i in 0..20 {
                    let id = format!("sess_t{t}_i{i}");
                    let session = make_fake_session(&id);
                    s.insert(id.clone(), session);
                    // 立即移除部分
                    if i % 2 == 0 {
                        s.remove(&id);
                    }
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        // 不死锁即通过；奇数 i 的 session 保留（每个线程 10 个）
        let remaining = sessions.len();
        assert_eq!(
            remaining, 40,
            "每线程 10 个奇数 i session 保留，4 线程共 40"
        );
    }

    #[tokio::test]
    async fn dashmap_concurrent_read_write_no_deadlock() {
        // 并发读（iter / get）+ 写（insert / remove），验证 DashMap 无死锁
        let sessions: Arc<DashMap<SessionId, Arc<Session>>> = Arc::new(DashMap::new());

        // 预填充
        for i in 0..10 {
            let id = format!("sess_init_{i}");
            sessions.insert(id, make_fake_session(&format!("init{i}")));
        }

        let reader = Arc::clone(&sessions);
        let writer = Arc::clone(&sessions);

        let r = tokio::spawn(async move {
            for _ in 0..100 {
                let _ = reader.iter().count();
                let _ = reader.get("sess_init_0");
            }
        });
        let w = tokio::spawn(async move {
            for i in 0..50 {
                let id = format!("sess_w_{i}");
                writer.insert(id.clone(), make_fake_session(&id));
                writer.remove(&id);
            }
        });

        // 若有死锁，这里会超时
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            r.await.unwrap();
            w.await.unwrap();
        })
        .await
        .expect("并发读写不应死锁");
    }

    // ── Phase 1 / Phase 6-A：session 清理测试 ──────────────────────

    /// ADR-0010：Lost session 不被 send_input 移除，保留供 reconnect_session 恢复。
    /// Lost session 的兜底清理由 idleReaper（30min 超时）负责。
    #[tokio::test]
    async fn cleanup_detached_session_preserves_lost_for_reconnect() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);

        // 手动构造一个 Lost session 插入 map（FakeHandle 立即 EOF → read task 退出 → Lost）
        let session = make_fake_session("sess_lost");
        mgr.sessions.insert("sess_lost".into(), session.clone());

        // 等 read task EOF → state Lost
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(session.state(), SessionState::Lost);

        // send_input 应返回 SessionClosed
        let err = mgr.send_input("sess_lost", b"ls\n").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_CLOSED");

        // ADR-0010：Lost session 应保留在 map 中供 reconnect
        assert!(
            mgr.sessions.contains_key("sess_lost"),
            "Lost session 应保留在 map 供 reconnect_session 恢复"
        );
    }

    /// Closed session（已显式关闭，不可恢复）应被 send_input 移除防泄漏。
    #[tokio::test]
    async fn cleanup_detached_session_removes_closed_from_map() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);

        // 构造 session → 等 Lost → close() → Closed
        let session = make_fake_session("sess_closed");
        mgr.sessions.insert("sess_closed".into(), session.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(session.state(), SessionState::Lost);
        session.close().await.unwrap();
        assert_eq!(session.state(), SessionState::Closed);

        // send_input 应返回 SessionClosed，且从 map 移除（Closed 不可恢复）
        let err = mgr.send_input("sess_closed", b"ls\n").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_CLOSED");
        assert!(
            !mgr.sessions.contains_key("sess_closed"),
            "Closed session 应从 map 移除防泄漏"
        );
    }

    // ── Phase 6-B：Lost 状态边界行为测试（ADR-0010 §4.6 契约 10） ──────

    /// FakeHandle 变体：read 永不返回（read task 挂起，session 保持 Ready）。
    /// 用于测试非 Lost 状态下的行为（如 reconnect 返回 NotLost）。
    struct FakeHandleNeverEof;

    #[async_trait]
    impl TerminalHandle for FakeHandleNeverEof {
        async fn read(&self) -> Result<Option<Bytes>, TermError> {
            std::future::pending().await
        }
        async fn write(&self, _data: &[u8]) -> Result<(), TermError> {
            Ok(())
        }
        async fn send_control(&self, _c: ControlKey) -> Result<(), TermError> {
            Ok(())
        }
        async fn resize(&self, _size: PtySize) -> Result<(), TermError> {
            Ok(())
        }
        async fn close(&self) -> Result<(), TermError> {
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// 构造一个已进入 Lost 状态的 session 并插入 mgr，返回 session_id。
    /// chunks 会被 read task 消费完，然后 read 返回 None → Lost（§4.6 契约 10）。
    async fn make_lost_session(mgr: &SessionManager, chunks: Vec<Bytes>) -> String {
        let id = mgr.next_session_id();
        let handle = Arc::new(FakeHandle {
            chunks: PLMutex::new(chunks),
        }) as Arc<dyn TerminalHandle>;
        let session = Arc::new(Session::new(
            id.clone(),
            "testhost".into(),
            PtySize::default(),
            handle,
        ));
        mgr.sessions.insert(id.clone(), session.clone());
        // 等 read task 消费完 chunks 并 EOF → Lost
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            session.state(),
            SessionState::Lost,
            "session 应进入 Lost 状态"
        );
        id
    }

    /// 契约 10：Session 进入 Lost 后，buffer 仍可读（disconnect 不销毁 Session）。
    #[tokio::test]
    async fn lost_state_buffer_still_readable() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let id = make_lost_session(&mgr, vec![Bytes::from_static(b"hello lost session\n")]).await;

        let result = mgr
            .read_output(
                &id,
                ReadOutputParams {
                    since_cursor: Some(0),
                    max_bytes: Some(4096),
                    ..Default::default()
                },
            )
            .await
            .expect("Lost 状态 read_output 应成功");
        assert!(!result.output.is_empty(), "Lost 状态 buffer 应仍有数据可读");
    }

    /// Lost 状态下 send_input 返回 SESSION_CLOSED（连接已断，不可写）。
    #[tokio::test]
    async fn lost_state_send_input_returns_session_closed() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let id = make_lost_session(&mgr, vec![Bytes::from_static(b"$ ")]).await;

        let err = mgr.send_input(&id, b"ls\n").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_CLOSED");
    }

    /// Lost 状态下 send_control 返回 SESSION_CLOSED（连接已断，不可写）。
    #[tokio::test]
    async fn lost_state_send_control_returns_session_closed() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let id = make_lost_session(&mgr, vec![Bytes::from_static(b"$ ")]).await;

        let err = mgr.send_control(&id, ControlKey::CtrlC).await.unwrap_err();
        assert_eq!(err.code(), "SESSION_CLOSED");
    }

    /// Lost 状态下 close_session 幂等（P3-2）：首次成功（Lost → Closed），
    /// 再次调用返回 Ok（MCP 工具契约 "Idempotent"，Agent 重试安全）。
    #[tokio::test]
    async fn close_session_on_lost_state_is_idempotent() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let id = make_lost_session(&mgr, vec![Bytes::from_static(b"$ ")]).await;

        // 首次 close：Lost → Closed，从 map 移除
        mgr.close_session(&id)
            .await
            .expect("Lost 状态 close_session 应成功");

        // 再次 close：已从 map 移除 → 幂等返回 Ok（不再 SESSION_NOT_FOUND）
        mgr.close_session(&id)
            .await
            .expect("close_session 应幂等：已关闭/不存在的 session 返回 Ok");
    }

    /// 从未存在的 session_id 调 close_session 同样幂等返回 Ok（P3-2）。
    #[tokio::test]
    async fn close_session_unknown_id_is_idempotent_ok() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        assert!(mgr.close_session("never-existed").await.is_ok());
        assert!(mgr.list_sessions().is_empty());
    }

    // ── P1-8：detach_session 校验失败不得销毁 session ──────────────

    /// 旧实现 remove 先于 downcast 校验：非 persistent session 返回
    /// InvalidArgument 但已从 map 移除，最后一个 Arc drop → read task abort /
    /// 连接释放 → 远端 shell 终止，后续所有调用 SESSION_NOT_FOUND。
    /// 修复后：校验失败 session 必须保留在 map（可重试 / 改走 close_session）。
    #[tokio::test]
    async fn detach_session_non_persistent_keeps_session_in_map() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let session = make_fake_session("sess_detach");
        mgr.sessions.insert("sess_detach".into(), session.clone());

        let err = mgr.detach_session("sess_detach").await.unwrap_err();
        assert_eq!(err.code(), "INVALID_ARGUMENT");
        assert!(
            mgr.sessions.contains_key("sess_detach"),
            "detach 校验失败后 session 应保留在 map（不被误杀）"
        );
    }

    /// detach 不存在的 session → SESSION_NOT_FOUND（且 map 仍为空）。
    #[tokio::test]
    async fn detach_session_unknown_returns_session_not_found() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr.detach_session("nonexistent").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");
    }

    /// 非 Lost 状态调 reconnect_session 返回 NotLost（current_state="ready"）。
    #[tokio::test]
    async fn reconnect_on_non_lost_returns_not_lost() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let id = mgr.next_session_id();
        let handle = Arc::new(FakeHandleNeverEof) as Arc<dyn TerminalHandle>;
        let session = Arc::new(Session::new(
            id.clone(),
            "testhost".into(),
            PtySize::default(),
            handle,
        ));
        mgr.sessions.insert(id.clone(), session.clone());
        assert_eq!(session.state(), SessionState::Ready);

        let result = mgr.reconnect_session(&id).await.unwrap();
        match result {
            ReconnectResult::NotLost {
                session_id,
                current_state,
            } => {
                assert_eq!(session_id, id);
                assert_eq!(current_state, "ready");
            }
            other => panic!("期望 NotLost，实际: {:?}", other),
        }
    }

    // ── Phase 2：Policy 集成测试 ─────────────────────────────────────

    #[tokio::test]
    async fn send_input_dangerous_command_returns_policy_denied() {
        // rm -rf / 命中 blocklist → POLICY_DENIED
        // Policy 检查在 session 查找前，无需真实 session
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .send_input("any_session", b"rm -rf /\n")
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_DENIED");
        assert!(!err.retriable());
    }

    #[tokio::test]
    async fn send_input_mkfs_returns_policy_denied() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .send_input("any", b"mkfs.ext4 /dev/sda1\n")
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_DENIED");
    }

    #[tokio::test]
    async fn send_input_sudo_returns_policy_needs_confirm() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .send_input("any", b"sudo apt update\n")
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_NEEDS_CONFIRM");
    }

    #[tokio::test]
    async fn send_input_normal_command_to_nonexistent_returns_session_not_found() {
        // Policy Allow → 继续查找 session → SESSION_NOT_FOUND
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr.send_input("nonexistent", b"ls\n").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");
    }

    #[tokio::test]
    async fn send_input_multiline_dangerous_denies_all() {
        // 多行输入，第二行命中 blocklist → POLICY_DENIED
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let input = b"ls -la\nrm -rf /\necho done\n";
        let err = mgr.send_input("any", input).await.unwrap_err();
        assert_eq!(err.code(), "POLICY_DENIED");
    }

    #[tokio::test]
    async fn sftp_transfer_to_dev_returns_policy_needs_confirm() {
        // upload 到 /dev/ → Confirm → POLICY_NEEDS_CONFIRM
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_transfer(
                "any",
                TransferDirection::Upload,
                PathBuf::from("/tmp/file"),
                "/dev/sda".to_string(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_NEEDS_CONFIRM");
    }

    #[tokio::test]
    async fn sftp_remove_recursive_system_dir_returns_policy_denied() {
        // 递归删除 /etc → Deny → POLICY_DENIED
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_remove("any", "/etc".to_string(), true)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_DENIED");
    }

    #[tokio::test]
    async fn sftp_remove_non_recursive_returns_policy_needs_confirm() {
        // 非递归删除 → Confirm → POLICY_NEEDS_CONFIRM
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_remove("any", "/tmp/file".to_string(), false)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_NEEDS_CONFIRM");
    }

    #[tokio::test]
    async fn sftp_chmod_777_system_dir_returns_policy_needs_confirm() {
        // chmod 777 /etc → Confirm → POLICY_NEEDS_CONFIRM
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_chmod("any", "/etc/passwd".to_string(), 0o777)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "POLICY_NEEDS_CONFIRM");
    }

    #[tokio::test]
    async fn sftp_chmod_normal_returns_session_not_found() {
        // chmod 644 普通路径 → Policy Allow → SESSION_NOT_FOUND
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_chmod("nonexistent", "/home/user/file".to_string(), 0o644)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");
    }

    #[tokio::test]
    async fn sftp_mkdir_nonexistent_session_returns_session_not_found() {
        // mkdir 普通路径 → 无 Policy 拦截 → SESSION_NOT_FOUND
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_mkdir("nonexistent", "/home/user/newdir".to_string(), 0o755)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");
    }

    #[tokio::test]
    async fn sftp_list_nonexistent_session_returns_session_not_found() {
        let mgr = SessionManager::new(Arc::new(FakeProvider) as Arc<dyn TerminalProvider>);
        let err = mgr
            .sftp_list("nonexistent", "/home/user".to_string())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND");
    }

    #[tokio::test]
    async fn custom_policy_manager_empty_chain_allows_dangerous() {
        // 空 PolicyManager（无 Policy）→ 所有命令 Allow
        let empty_policy = Arc::new(PolicyManager::new());
        let mgr = SessionManager::with_policy(
            Arc::new(FakeProvider) as Arc<dyn TerminalProvider>,
            PathPolicy::default_from_cwd(),
            empty_policy,
        );
        // 无 Policy 拦截，rm -rf / 不会被拒（但 session 不存在 → SESSION_NOT_FOUND）
        let err = mgr.send_input("any", b"rm -rf /\n").await.unwrap_err();
        assert_eq!(err.code(), "SESSION_NOT_FOUND", "空 Policy 链不拦截");
    }

    // ── Phase 5-B：parse_remote_env 单元测试 ───────────────────────

    #[test]
    fn parse_remote_env_extracts_all_fields() {
        let output = concat!(
            "__ENV_START__\n",
            "Linux myhost 5.15.0-91-generic #101-Ubuntu SMP x86_64 GNU/Linux\n",
            "SHELL=/bin/bash\n",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n",
            "TOOL:python:/usr/bin/python3\n",
            "TOOL:python3:/usr/bin/python3\n",
            "TOOL:node:/usr/bin/node\n",
            "TOOL:npm:/usr/bin/npm\n",
            "TOOL:rustc:\n",
            "TOOL:cargo:\n",
            "TOOL:go:/usr/local/go/bin/go\n",
            "TOOL:docker:/usr/bin/docker\n",
            "TOOL:git:/usr/bin/git\n",
            "__ENV_END__\n",
        );
        let info = parse_remote_env(output).unwrap();
        assert!(info.os.contains("Linux myhost"));
        assert_eq!(info.shell, "/bin/bash");
        assert!(info.path.contains("/usr/bin"));
        assert_eq!(info.tools.len(), 9);
        assert_eq!(info.tools[0].name, "python");
        assert_eq!(info.tools[0].path, "/usr/bin/python3");
        assert!(info.tools[0].installed);
        assert_eq!(info.tools[4].name, "rustc");
        assert_eq!(info.tools[4].path, "");
        assert!(!info.tools[4].installed);
    }

    #[test]
    fn parse_remote_env_missing_markers_returns_error() {
        assert!(parse_remote_env("no markers here").is_err());
        assert!(parse_remote_env("__ENV_START__\nbut no end").is_err());
    }

    #[test]
    fn parse_remote_env_empty_tools() {
        let output = concat!(
            "__ENV_START__\n",
            "Darwin host 23.0.0 Darwin Kernel arm64\n",
            "SHELL=/bin/zsh\n",
            "PATH=/usr/bin:/bin\n",
            "__ENV_END__\n",
        );
        let info = parse_remote_env(output).unwrap();
        assert!(info.os.contains("Darwin"));
        assert_eq!(info.shell, "/bin/zsh");
        assert_eq!(info.tools.len(), 0);
    }
}
