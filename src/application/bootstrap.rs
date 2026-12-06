//! BootstrapHost —— 把 Host 初始化为长期可 key 认证的 SSH 主机（ADR-0009）。
//!
//! ```text
//! BootstrapHost::bootstrap(host_alias)
//!   ├── sshconfig::resolve(alias) → Host
//!   ├── connect_unauthenticated → 尝试 key 认证
//!   │   └── 成功 → AlreadyConfigured
//!   ├── ensure_identity_file（生成 ed25519 keypair 如需）
//!   ├── CredentialProvider::request_password
//!   │   └── 用户取消 → Cancelled
//!   ├── authenticate_with_password
//!   │   └── 失败 → AuthenticationFailed
//!   ├── deploy_public_key（幂等写入 authorized_keys）
//!   ├── 重连 + key 认证验证
//!   │   └── 失败 → BootstrapFailed
//!   └── Bootstrapped（含 hint：建议用户手动改 hosts.toml 的 auth=key，ADR-0017 §2.8）
//! ```
//!
//! 关键约束（ADR-0009 / ADR-0017 §2.2）：
//! - 密码经 `CredentialProvider` 获取，仅在 SSH 认证瞬间 `reveal()`，用完立即 drop（Zeroize）
//! - 公钥部署幂等（`grep -qFe` 检查已存在，避免重复写入），且注入安全：
//!   key 行经 base64 解码追加、grep 模式单引号转义（公钥 comment 字段用户可控，
//!   原文不能拼进 shell 命令）
//! - **不修改 hosts.toml**：bootstrap 只改变 Remote State（authorized_keys），
//!   Host Policy 是用户意图，配置修改由用户显式完成（hint 仅为建议）
//! - 不修改 `ssh.rs` 逻辑，仅复用 `connect_unauthenticated` / `authenticate_session` /
//!   `authenticate_with_password` 三个公开函数

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::prelude::*;
use russh::client::Handle;
use russh::ChannelMsg;
use serde::Serialize;

use crate::domain::credential::{CredentialError, CredentialProvider, PasswordRequest};
use crate::domain::provider::{Host, TermError};
use crate::infrastructure::ssh::{self, SshClientHandler};
use crate::infrastructure::sshconfig;
use crate::infrastructure::username_store;

/// bootstrap_host 结果（ADR-0009 §3 / ADR-0017 §2.8）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BootstrapResult {
    /// 已有可用 key 认证，无需 bootstrap。
    AlreadyConfigured {
        host: String,
        authentication: String,  // "public_key"
        identity_source: String, // "ssh_agent" / "identity_file"
    },
    /// bootstrap 成功。
    Bootstrapped {
        host: String,
        authentication: String,  // "public_key"
        identity_source: String, // "identity_file"
        /// 非阻塞提示（ADR-0017 §2.8）：host 现已支持 key 认证，建议用户手动
        /// 把 hosts.toml 的 `auth` 改为 `key`。TermBridge **不**自动修改配置
        /// （§2.2 不可变原则）。用 `hint` 而非 `auth` 字段承载——避免调用方
        /// 误以为 TermBridge 已修改 host policy。
        hint: String,
    },
    /// 用户取消密码输入。
    Cancelled { host: String },
    /// 用户未在超时窗口内响应密码输入（ADR-0019，默认 5 分钟）。
    TimedOut { host: String, timeout_secs: u64 },
    /// 密码错误。
    AuthenticationFailed { host: String },
    /// 公钥部署成功但 key 重连验证失败。
    BootstrapFailed { host: String, reason: String },
}

/// bootstrap 成功后的 hint 文本（ADR-0017 §2.8）。
///
/// bootstrap 只改变 Remote State（authorized_keys 增加了公钥），**不修改**
/// Host Policy（hosts.toml 是用户意图，§2.2 不可变原则）。配置修改必须由
/// 用户显式完成——hint 只是非阻塞建议。
pub const BOOTSTRAP_HINT: &str =
    "Host now supports key authentication; consider changing host policy to auth=key in hosts.toml.";

/// BootstrapHost：把 Host 初始化为长期可 key 认证的 SSH 主机（ADR-0009）。
///
/// 持有 `CredentialProvider` trait 对象，通过依赖注入获取密码，
/// Core 层不直接依赖任何平台 UI API。
pub struct BootstrapHost {
    credential_provider: Arc<dyn CredentialProvider>,
}

impl BootstrapHost {
    pub fn new(credential_provider: Arc<dyn CredentialProvider>) -> Self {
        Self {
            credential_provider,
        }
    }

    /// 执行 ADR-0009 §4 bootstrap 流程。
    ///
    /// 返回 `BootstrapResult` 描述最终状态；仅在不可预期错误（连接失败、
    /// host key 拒绝等）时返回 `Err(TermError)`。
    pub async fn bootstrap(&self, host_alias: &str) -> Result<BootstrapResult, TermError> {
        // 步骤 1：解析 SSH config（ssh -G）
        let host = sshconfig::resolve(host_alias).await?;

        // 步骤 2-3：连接（不认证，内部校验 host key）+ 尝试 key 认证
        // 保留 connected 整体存活，确保 ProxyJump 跳板机隧道在 session 使用期间不断开
        let mut connected = ssh::connect_unauthenticated(&host).await?;
        let key_auth_result = ssh::authenticate_session_with_options(
            &mut connected.handle,
            &host.user,
            &host.identity_files,
            host.identities_only,
            host.identity_agent.as_deref(),
        )
        .await;

        match key_auth_result {
            Ok(via) => {
                return Ok(BootstrapResult::AlreadyConfigured {
                    host: host_alias.to_string(),
                    authentication: "public_key".into(),
                    identity_source: via.to_string(),
                });
            }
            Err(TermError::AuthFailed) => {}
            Err(e) => return Err(e),
        }
        drop(connected);

        // 步骤 4：确保有 IdentityFile（无则生成 ed25519 keypair）
        let key_path = ensure_identity_file(&host).await?;

        // 步骤 5：请求密码
        let cred = match self
            .credential_provider
            .request_password(PasswordRequest {
                host: host.hostname.clone(),
                user: host.user.clone(),
                reason: "bootstrap: deploy public key to authorized_keys".into(),
            })
            .await
        {
            Ok(p) => p,
            Err(CredentialError::Cancelled) => {
                return Ok(BootstrapResult::Cancelled {
                    host: host_alias.into(),
                });
            }
            Err(CredentialError::Timeout(secs)) => {
                // ADR-0019：超时是正常终态（用户离开桌面），不是错误——
                // Agent 可提示用户重新发起 bootstrap
                return Ok(BootstrapResult::TimedOut {
                    host: host_alias.into(),
                    timeout_secs: secs,
                });
            }
            Err(CredentialError::HelperFailed(msg)) => {
                return Err(TermError::InvalidArgument(msg));
            }
            Err(CredentialError::Unsupported(msg)) => {
                return Err(TermError::InvalidArgument(msg));
            }
        };

        // 有效用户名：对话框中实际确认/编辑的（None = helper 未提供，回退
        // ssh config 解析的 host.user）。用户可能把预填的 config User 改成
        // 自定义登录名（如 root → 普通用户），必须用改后的值认证
        let effective_user = cred.user.clone().unwrap_or_else(|| host.user.clone());
        if effective_user != host.user {
            tracing::info!(
                host = %host.hostname,
                config_user = %host.user,
                effective_user = %effective_user,
                "用户在凭据对话框中修改了用户名"
            );
        }

        // 步骤 6：重连 + 密码认证（用有效用户名 + 30s 超时保护）
        let mut connected = ssh::connect_unauthenticated(&host).await?;
        let ok = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ssh::authenticate_with_password(
                &mut connected.handle,
                &effective_user,
                cred.secret.reveal(),
            ),
        )
        .await
        .map_err(|_| TermError::OperationTimeout {
            operation: "bootstrap.authenticate_with_password".into(),
            session_id: None,
        })??;
        drop(cred); // 立即 Zeroize

        if !ok {
            return Ok(BootstrapResult::AuthenticationFailed {
                host: host_alias.into(),
            });
        }

        // 密码认证成功：记住该 host 的用户名（仅当不是显式 user@host 别名）
        if !host_alias.contains('@') {
            username_store::remember(&host.hostname, &effective_user);
        }

        // 步骤 7：部署公钥到远端 authorized_keys（幂等）
        let public_key = read_public_key(&key_path).await?;
        deploy_public_key(&mut connected.handle, &public_key).await?;

        // 步骤 8：关闭密码连接
        drop(connected);

        // 步骤 9：重连 + key 认证验证（key 部署到了 effective_user 的 authorized_keys）
        let mut connected = ssh::connect_unauthenticated(&host).await?;
        let identity_files = vec![key_path];
        let via = match ssh::authenticate_session_with_options(
            &mut connected.handle,
            &effective_user,
            &identity_files,
            host.identities_only,
            host.identity_agent.as_deref(),
        )
        .await
        {
                Ok(v) => v,
                Err(TermError::AuthFailed) => {
                    return Ok(BootstrapResult::BootstrapFailed {
                        host: host_alias.into(),
                        reason: "key auth verification failed after install".into(),
                    });
                }
                Err(e) => return Err(e),
            };

        // 步骤 10：Bootstrapped
        Ok(BootstrapResult::Bootstrapped {
            host: host_alias.into(),
            authentication: "public_key".into(),
            identity_source: via.to_string(),
            // ADR-0017 §2.8：hint 非阻塞提示，不修改 hosts.toml
            hint: BOOTSTRAP_HINT.into(),
        })
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 辅助函数
// ───────────────────────────────────────────────────────────────────────────

/// 确保 Host 有可用的 IdentityFile。
///
/// - `host.identity_files` 非空 → 返回第一个
/// - 为空且 `~/.ssh/id_ed25519` 已存在 → 返回该路径
/// - 为空且不存在 → 调用 `ssh-keygen -t ed25519` 生成 keypair
async fn ensure_identity_file(host: &Host) -> Result<PathBuf, TermError> {
    if let Some(first) = host.identity_files.first() {
        return Ok(first.clone());
    }

    // Windows 优先 dirs::home_dir()（读 USERPROFILE），避免 Git Bash 设置 MSYS
    // HOME=/c/Users/... 导致 Windows std::fs 找不到密钥或重复覆盖已有 key
    let home = dirs::home_dir().ok_or_else(|| {
        TermError::InvalidArgument("cannot determine home dir".into())
    })?;
    let ssh_dir = home.join(".ssh");
    let key_path = ssh_dir.join("id_ed25519");

    if key_path.exists() {
        return Ok(key_path);
    }

    tokio::fs::create_dir_all(&ssh_dir).await.ok();
    // 非 UTF-8 的 HOME（Windows 上合法）不能 to_str().unwrap()（panic），
    // 返回明确的 TermError
    let key_path_str = key_path.to_str().ok_or_else(|| {
        TermError::InvalidArgument(format!(
            "identity file path is not valid UTF-8: {}",
            key_path.display()
        ))
    })?;
    let keygen_fut = tokio::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-f", key_path_str, "-N", "", "-q"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), keygen_fut)
        .await
        .map_err(|_| TermError::OperationTimeout {
            operation: "ssh-keygen".into(),
            session_id: None,
        })?
        .map_err(|e| TermError::InvalidArgument(format!("ssh-keygen failed: {e}")))?;
    if !output.status.success() {
        return Err(TermError::InvalidArgument(format!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(key_path)
}

/// 读取公钥文件内容（`<key_path>.pub`），trim 尾部换行。
///
/// 必须通过 OsString 追加 `.pub` 而非 `with_extension("pub")`（后者会把
/// `id_ed25519.work` 变成 `id_ed25519.pub` 误部署其他密钥！）。若 `.pub` 不存在
/// 且私钥无密码，回退从私钥直接推导 OpenSSH 公钥行。
async fn read_public_key(key_path: &Path) -> Result<String, TermError> {
    let mut pub_os = key_path.as_os_str().to_os_string();
    pub_os.push(".pub");
    let pub_path = PathBuf::from(pub_os);
    match tokio::fs::read_to_string(&pub_path).await {
        Ok(content) => Ok(content.trim().to_string()),
        Err(read_err) => {
            if let Ok(secret_key) = russh::keys::load_secret_key(key_path, None) {
                if let Ok(openssh_pub) = secret_key.public_key().to_openssh() {
                    return Ok(openssh_pub.trim().to_string());
                }
            }
            Err(TermError::InvalidArgument(format!(
                "read public key '{}': {read_err}",
                pub_path.display()
            )))
        }
    }
}

/// shell 单引号字面量转义（POSIX sh）。
///
/// 把任意字符串包成安全的单引号字面量：单引号内除 `'` 外所有字符（`$`、
/// 反引号、`\`、`;`、换行等）都是字面量；`'` 用 `'\''` 序列表示
/// （闭引号 + 反斜杠转义引号 + 开引号）。用于把用户可控内容（公钥 comment
/// 字段）拼进远端命令而不产生注入。
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// 构造公钥部署命令（幂等 + 注入安全，P2-11）。
///
/// - 幂等：`grep -qFe <key 字面量>` 检查已存在则不追加（与旧 `grep -qF` 行为
///   一致，`-e` 防止模式以 `-` 开头被当作选项）。
/// - 注入安全：公钥的 comment 字段用户可控，原文（含 `'`）不能直接拼进命令。
///   key 行先本地 base64 编码，远端 `printf '%s' <b64> | base64 -d` 解码后追加，
///   追加路径不含任何可被 shell 解释的原始内容；grep 模式经
///   `shell_single_quote` 转义为字面量。
fn build_deploy_public_key_cmd(public_key: &str) -> String {
    // 编码含结尾换行的公钥行，并在追加前确保非空文件末行先换行（防止与旧 key 粘连破坏双方，P0-10）
    let key_with_nl = format!("{public_key}\n");
    let key_b64 = BASE64_STANDARD.encode(key_with_nl.as_bytes());
    format!(
        r#"mkdir -p ~/.ssh && chmod 700 ~/.ssh && touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && (grep -qFe {key_pattern} ~/.ssh/authorized_keys || {{ [ ! -s ~/.ssh/authorized_keys ] || [ -z "$(tail -c 1 ~/.ssh/authorized_keys)" ] || printf '\n' >> ~/.ssh/authorized_keys; printf '%s' {b64} | base64 -d >> ~/.ssh/authorized_keys; }})"#,
        key_pattern = shell_single_quote(public_key),
        b64 = shell_single_quote(&key_b64),
    )
}

/// 在已认证的 session 上开 channel 执行公钥部署命令（幂等）。
///
/// 命令：确保 `~/.ssh` 存在且权限正确 + 公钥未重复写入（`grep -qFe` 字面量
/// 检查），不存在则经 base64 解码追加（注入安全，见
/// `build_deploy_public_key_cmd`）。
async fn deploy_public_key(
    session: &mut Handle<SshClientHandler>,
    public_key: &str,
) -> Result<(), TermError> {
    const DEPLOY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    let mut channel = tokio::time::timeout(DEPLOY_TIMEOUT, session.channel_open_session())
        .await
        .map_err(|_| TermError::OperationTimeout {
            operation: "deploy_public_key.channel_open".into(),
            session_id: None,
        })?
        .map_err(|e| TermError::ChannelError(format!("open channel: {e}")))?;

    let cmd = build_deploy_public_key_cmd(public_key);

    tokio::time::timeout(DEPLOY_TIMEOUT, channel.exec(true, cmd.as_str()))
        .await
        .map_err(|_| TermError::OperationTimeout {
            operation: "deploy_public_key.exec".into(),
            session_id: None,
        })?
        .map_err(|e| TermError::ChannelError(format!("exec: {e}")))?;

    let mut exit_code: Option<u32> = None;
    let wait_res = tokio::time::timeout(DEPLOY_TIMEOUT, async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status);
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => continue,
            }
        }
    })
    .await;
    if wait_res.is_err() {
        return Err(TermError::OperationTimeout {
            operation: "deploy_public_key.wait".into(),
            session_id: None,
        });
    }

    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), channel.eof()).await;

    match exit_code {
        Some(0) | None => Ok(()),
        Some(code) => Err(TermError::ChannelError(format!(
            "deploy public key failed: exit code {code}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── ADR-0017 §2.8：bootstrap 成功后的 hint 合同 ────────────────────

    #[test]
    fn bootstrapped_serializes_with_hint_and_without_auth() {
        // §2.8：hint 承载"考虑改 host policy"建议；用 hint 而非 auth 字段，
        // 避免调用方误以为 TermBridge 已修改 hosts.toml（§2.2 不可变原则）
        let result = BootstrapResult::Bootstrapped {
            host: "prod".into(),
            authentication: "public_key".into(),
            identity_source: "identity_file".into(),
            hint: BOOTSTRAP_HINT.into(),
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["status"], "bootstrapped");
        assert_eq!(json["authentication"], "public_key");
        let hint = json["hint"].as_str().unwrap();
        assert!(hint.contains("auth=key"), "hint 应建议改 auth=key: {hint}");
        assert!(
            hint.contains("hosts.toml"),
            "hint 应指向 hosts.toml: {hint}"
        );
        // 无 auth 字段——TermBridge 没有修改 host policy，只是给了建议
        assert!(
            json.get("auth").is_none(),
            "hint 不得出现在 auth 字段: {json}"
        );
    }

    #[test]
    fn bootstrapped_hint_is_advisory_not_a_config_change_statement() {
        // §2.8：hint 是"考虑修改"的非阻塞建议，不是"已修改"的陈述
        assert!(
            BOOTSTRAP_HINT.starts_with("Host now supports key authentication; consider"),
            "hint 应以建议语气开头: {BOOTSTRAP_HINT}"
        );
        assert!(
            !BOOTSTRAP_HINT.contains("changed host policy"),
            "hint 不得宣称已修改 host policy: {BOOTSTRAP_HINT}"
        );
    }

    // ── ADR-0019：超时是正常终态，不是错误 ────────────────────────────

    #[test]
    fn timed_out_serializes_with_status_and_window() {
        let result = BootstrapResult::TimedOut {
            host: "prod".into(),
            timeout_secs: 300,
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["status"], "timed_out");
        assert_eq!(json["host"], "prod");
        assert_eq!(json["timeout_secs"], 300);
    }

    // ── P2-11：shell 注入安全 + 非 UTF-8 HOME ──────────────────────────

    #[test]
    fn shell_single_quote_wraps_plain_string() {
        assert_eq!(shell_single_quote("abc"), "'abc'");
        assert_eq!(shell_single_quote(""), "''");
    }

    #[test]
    fn shell_single_quote_escapes_embedded_single_quotes() {
        // ' → '\''（闭引号 + 反斜杠转义引号 + 开引号）
        assert_eq!(shell_single_quote("it's"), "'it'\\''s'");
        // 单个 ' → ''\'''（空串 + 转义引号 + 空串）
        assert_eq!(shell_single_quote("'"), r"''\'''");
        assert_eq!(shell_single_quote("a'b'c"), "'a'\\''b'\\''c'");
    }

    #[test]
    fn shell_single_quote_keeps_metacharacters_literal() {
        // $ ` \ ; 在单引号内均为字面量（除 `'` 外无需转义）
        assert_eq!(
            shell_single_quote("a$(touch /tmp/pwned)b"),
            "'a$(touch /tmp/pwned)b'"
        );
        assert_eq!(shell_single_quote("a`id`b;c\\d"), "'a`id`b;c\\d'");
    }

    #[test]
    fn deploy_cmd_appends_via_base64_and_escapes_grep_pattern() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI user@host";
        let cmd = build_deploy_public_key_cmd(key);
        // 追加走 base64 解码（含结尾换行），原文不进入 shell 可解释位置
        let expected_b64 = BASE64_STANDARD.encode(format!("{key}\n").as_bytes());
        assert!(
            cmd.contains(&format!(
                "printf '%s' {}",
                shell_single_quote(&expected_b64)
            )),
            "追加路径应为 base64: {cmd}"
        );
        assert!(
            cmd.contains("| base64 -d >> ~/.ssh/authorized_keys"),
            "追加路径应经 base64 -d: {cmd}"
        );
        // 旧的裸 `echo '<原文>'` 不应出现
        assert!(!cmd.contains("echo '"), "不得再用 echo 拼原文: {cmd}");
        // 幂等 grep 用转义后的字面量
        assert!(
            cmd.contains(&format!("grep -qFe {}", shell_single_quote(key))),
            "grep 模式应转义: {cmd}"
        );
    }

    #[test]
    fn deploy_cmd_neutralizes_quote_injection_in_comment() {
        // comment 字段含 `'`：旧实现 `echo '{}'` 会闭合引号执行注入片段；
        // 新实现中 grep 模式必须完整转义（含 '\''），且追加路径只含 base64
        let malicious = "ssh-ed25519 AAAA x' ; touch /tmp/pwned #";
        let cmd = build_deploy_public_key_cmd(malicious);
        // 完整转义后的字面量出现
        assert!(cmd.contains(shell_single_quote(malicious).as_str()));
        // 转义序列存在（原始 `'` 已被 '\'' 替换）
        assert!(cmd.contains("'\\''"), "应含 \\'\\'' 转义序列: {cmd}");
        // 追加路径只含 base64（原文不出现在 echo/printf 的可解释位置）
        assert!(!cmd.contains("echo '"));
        let b64 = BASE64_STANDARD.encode(format!("{malicious}\n").as_bytes());
        assert!(!b64.contains('\''), "base64 输出不应含引号");
        assert!(cmd.contains(shell_single_quote(&b64).as_str()));
    }
}
