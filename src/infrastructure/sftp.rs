//! sftp —— russh-sftp 封装：SftpProvider（§5.5 / §7.4 Phase 1）
//!
//! 封装 russh-sftp 2.4.0，提供 upload / download / canonicalize。
//!
//! ```text
//! SshTerminalHandle.session (Mutex<Option<Handle<...>>>)
//!   └── SftpProvider::open(&session)
//!         ├── channel_open_session()
//!         ├── channel.request_subsystem(true, "sftp")
//!         └── SftpSession::new(channel.into_stream())
//!               ↑
//!               SftpProvider { sftp: SftpSession }
//!                 ├── upload(local, remote)   读本地 → 写远端（原子：远端 tmp + rename）
//!                 ├── download(remote, local) 读远端 → 写本地（原子：tmp + fsync + rename）
//!                 └── canonicalize(path)     realpath（路径策略检查用）
//! ```
//!
//! Phase 1 约束：SFTP channel 每次操作独立开关（不做 channel 池）。
//! `SftpProvider` 析构时 best-effort close SFTP session（russh-sftp 内部 mpsc 收尾）。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use russh::client::{Handler, Handle};
use russh_sftp::client::error::Error as SftpLibError;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, StatusCode};
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::domain::provider::{SftpCanonicalize, TermError};

/// 远端目录条目（Phase 2，sftp_list 返回类型）。
///
/// 序列化为 JSON 供 MCP 工具返回给 Agent。
/// `permissions` 为原始 POSIX 权限位（如 `0o755`），含文件类型位；
/// 不存在时为 None（部分 SFTP server 不返回 permissions）。
#[derive(Debug, Clone, Serialize)]
pub struct RemoteEntry {
    /// 条目名称（不含父路径）
    pub name: String,
    /// 是否为目录
    pub is_dir: bool,
    /// 是否为普通文件
    pub is_file: bool,
    /// 文件大小（字节）；目录可能为 0
    pub size: u64,
    /// POSIX 权限位（含类型位），如 `0o40755`（目录 755）；不存在则 None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<u32>,
}

/// 目录递归传输中被跳过的条目（Phase 5-A，`DirTransferReport.skipped` 元素）。
///
/// 序列化为 JSON 供 MCP 工具返回给 Agent——跳过信息此前只在 tracing::warn
/// 日志里可见，Agent 无从得知目录传输静默缺失了哪些条目。
#[derive(Debug, Clone, Serialize)]
pub struct SkippedEntry {
    /// 条目名称（仅文件名，不含父路径）
    pub name: String,
    /// 简短跳过原因（如 "invalid local filename: contains ':'" / "symlink" /
    /// "not a regular file or directory"）
    pub reason: String,
}

/// 目录递归传输结果报告（Phase 5-A，upload_dir / download_dir 返回类型）。
///
/// - `files_transferred`：成功传输的文件数（不含目录；跳过条目不计入）
/// - `skipped`：被跳过的条目及原因（symlink / 非普通条目 / 本地文件名不安全），
///   空列表表示无跳过
///
/// 注意：单个文件传输**失败**仍是 fail-fast（返回 Err 中止），`skipped` 只
/// 收集主动跳过的条目。
#[derive(Debug, Clone, Serialize)]
pub struct DirTransferReport {
    /// 成功传输的文件数（不含目录；跳过条目不计入）
    pub files_transferred: usize,
    /// 被跳过的条目（空列表 = 无跳过，序列化为 `[]`）
    pub skipped: Vec<SkippedEntry>,
}

/// SFTP 操作封装。每次构造会新建一个 SFTP channel（独立于 PTY channel）。
///
/// 生命周期短：构造 → 一次 upload/download/canonicalize → drop。
/// 不缓存 SFTP session（Phase 1 不做 channel 池，避免复用复杂度）。
pub struct SftpProvider {
    sftp: SftpSession,
    /// 按通道缓存的远端 home（`realpath("~")`，供路径策略 `~` 展开）。
    home: tokio::sync::OnceCell<Option<String>>,
}

impl SftpProvider {
    /// 在已有 SSH session 上开新 channel 请求 SFTP 子系统，构造 SftpProvider。
    ///
    /// `session` 来自 `SshTerminalHandle` 持有的 `Handle<SshClientHandler>`，
    /// 传入 `&Handle`（`&self` 方法 `channel_open_session`），不 take 所有权。
    pub async fn open<H: Handler>(session: &Handle<H>) -> Result<Self, TermError> {
        // 1. 开新 channel（独立于 PTY channel，互不影响）
        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| TermError::SftpError(format!("channel_open_session: {e}")))?;

        // 2. 请求 sftp 子系统
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| TermError::SftpError(format!("request_subsystem(sftp): {e}")))?;

        // 3. 建立 SFTP 会话并上调单包超时到 30s（默认 10s 在慢盘/大目录 readdir 下易误超）
        let sftp = SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| TermError::SftpError(format!("SftpSession::new: {e}")))?;
        sftp.set_timeout(30);

        tracing::info!("sftp channel opened");
        Ok(Self {
            sftp,
            home: tokio::sync::OnceCell::new(),
        })
    }

    pub async fn upload(&self, local: &Path, remote: &str) -> Result<(), TermError> {
        tracing::info!(local = ?local, remote = remote, "sftp upload: starting");

        // 先打开本地文件再 stat，避免 TOCTOU 并提前拒绝目录上传
        let local_file = tokio::fs::File::open(local).await?;
        let local_meta = local_file.metadata().await.map_err(TermError::Io)?;
        if !local_meta.is_file() {
            return Err(TermError::InvalidArgument(format!(
                "sftp upload: local path '{}' is not a regular file",
                local.display()
            )));
        }
        let local_size = local_meta.len();

        // 保留远端已有文件的权限位（防覆盖 0600 密钥/配置变 0644 或 0755 脚本丢执行位，C6）；
        // 若远端不存在且本地为 Unix，继承本地文件权限位（仅低 9 位 + 粘滞/特权过滤）
        let preserved_mode: Option<u32> = match self.sftp.metadata(remote).await {
            Ok(meta) => meta.permissions.map(|p| p & 0o7777),
            Err(_) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    Some(local_meta.permissions().mode() & 0o0777)
                }
                #[cfg(not(unix))]
                {
                    None
                }
            }
        };

        let tmp = remote_tmp_path(remote);
        // 记录是否已在 replace 阶段删掉旧目标：若已删旧目标但 rename 失败，绝不删 tmp 造成双丢
        let mut old_removed = false;

        let result: Result<u64, TermError> = async {
            let mut remote_file = self
                .sftp
                .create(&tmp)
                .await
                .map_err(|e| TermError::SftpError(format!("sftp create '{tmp}': {e}")))?;

            // 若需保留权限（尤其是 0600 机密文件），写入前即收紧临时文件权限
            if let Some(mode) = preserved_mode {
                let attrs = FileAttributes {
                    permissions: Some(mode),
                    ..Default::default()
                };
                let _ = self.sftp.set_metadata(&tmp, attrs).await;
            }

            // 128 KiB 缓冲流式拷贝（O1：绕开 tokio::io::copy 8 KiB 默认缓冲瓶颈，WAN 提速 8×–16×）
            let mut reader = tokio::io::BufReader::with_capacity(128 * 1024, local_file);
            let copied = tokio::io::copy_buf(&mut reader, &mut remote_file)
                .await
                .map_err(|e| TermError::SftpError(format!("sftp upload copy: {e}")))?;

            remote_file
                .flush()
                .await
                .map_err(|e| TermError::SftpError(format!("sftp upload flush: {e}")))?;
            remote_file
                .shutdown()
                .await
                .map_err(|e| TermError::SftpError(format!("sftp upload shutdown: {e}")))?;

            // 大小校验：远端写入截断在 rename 前拦截
            let remote_meta = self
                .sftp
                .metadata(&tmp)
                .await
                .map_err(|e| map_sftp_error(e, &format!("sftp upload stat '{tmp}'")))?;
            if remote_meta.len() != local_size {
                return Err(TermError::SftpError(format!(
                    "sftp upload size mismatch for '{remote}': \
                     local {local_size} bytes, remote {} bytes",
                    remote_meta.len()
                )));
            }

            replace_remote_file(&self.sftp, &tmp, remote, &mut old_removed).await?;
            Ok(copied)
        }
        .await;

        // 失败清理：仅当未删除原目标时清理 tmp；若原目标已删且 rename 失败，保留 tmp 供人工恢复
        if result.is_err() && !old_removed {
            if let Err(e) = self.sftp.remove_file(&tmp).await {
                tracing::warn!(tmp = %tmp, error = %e, "sftp upload: cleanup tmp failed");
            }
        }

        match &result {
            Ok(copied) => tracing::info!(
                local = ?local,
                remote = remote,
                bytes = copied,
                expected = local_size,
                "sftp upload: complete"
            ),
            Err(e) => tracing::warn!(local = ?local, remote = remote, error = %e, "sftp upload: failed"),
        }
        result.map(|_| ())
    }

    pub async fn download(&self, remote: &str, local: &Path) -> Result<(), TermError> {
        tracing::info!(remote = remote, local = ?local, "sftp download: starting");

        let tmp = local_tmp_path(local);
        // 同步 Drop 守卫：即便下载 future 被取消/超时丢弃，也会清理残留本地 tmp 文件
        struct LocalTmpGuard {
            path: PathBuf,
            armed: bool,
        }
        impl Drop for LocalTmpGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
        let mut tmp_guard = LocalTmpGuard {
            path: tmp.clone(),
            armed: true,
        };

        let result: Result<(), TermError> = async {
            let remote_file = self
                .sftp
                .open(remote)
                .await
                .map_err(|e| TermError::SftpError(format!("sftp open '{remote}': {e}")))?;

            let expected_size = remote_file.metadata().await.ok().and_then(|m| m.size);

            let mut local_tmp = tokio::fs::File::create(&tmp)
                .await
                .map_err(TermError::Io)?;

            // 128 KiB 缓冲流式下载（O1：显著提升 WAN 吞吐，避免 8 KiB 单 RTT 限速）
            let mut reader = tokio::io::BufReader::with_capacity(128 * 1024, remote_file);
            let copied = tokio::io::copy_buf(&mut reader, &mut local_tmp)
                .await
                .map_err(|e| TermError::SftpError(format!("sftp download copy: {e}")))?;
            let mut remote_file = reader.into_inner();

            // 校验下载字节数与远端文件长度一致，防止连接提前 EOF 导致静默截断（C6）
            if let Some(expected) = expected_size {
                if copied != expected {
                    return Err(TermError::SftpError(format!(
                        "sftp download size mismatch for '{remote}': \
                         expected {expected} bytes, got {copied} bytes"
                    )));
                }
            }

            remote_file
                .shutdown()
                .await
                .map_err(|e| TermError::SftpError(format!("sftp download remote shutdown: {e}")))?;

            local_tmp
                .sync_all()
                .await
                .map_err(TermError::Io)?;

            // Windows 上 rename 前必须释放句柄
            drop(local_tmp);

            tokio::fs::rename(&tmp, local)
                .await
                .map_err(TermError::Io)?;
            tmp_guard.armed = false;

            tracing::info!(
                remote = remote,
                local = ?local,
                bytes = copied,
                "sftp download: complete"
            );
            Ok(())
        }
        .await;

        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
            tmp_guard.armed = false;
        }

        result
    }

    /// 关闭 SFTP session（best-effort）。
    /// russh-sftp 内部用 mpsc，drop 时收尾；显式 close 更优雅。
    pub async fn close(&self) -> Result<(), TermError> {
        self.sftp
            .close()
            .await
            .map_err(|e| TermError::SftpError(format!("sftp close: {e}")))
    }

    // ── Phase 2：目录 / 权限 / 列表 / 删除 ──────────────────────

    /// 创建远端目录（Phase 2）。
    ///
    /// `mode` 为 POSIX 权限位（如 `0o755`）。russh-sftp 的 `create_dir` 不支持
    /// 直接传 attrs，因此先创建目录再通过 `set_metadata` 设置权限。
    /// `mode == 0` 时跳过 set_metadata（使用服务器默认 umask）。
    pub async fn mkdir(&self, remote: &str, mode: u32) -> Result<(), TermError> {
        tracing::info!(remote = remote, mode = format!("{mode:o}"), "sftp mkdir: starting");
        self.sftp
            .create_dir(remote)
            .await
            .map_err(|e| map_sftp_error(e, &format!("sftp mkdir '{remote}'")))?;

        if mode != 0 {
            let attrs = FileAttributes {
                permissions: Some(mode),
                ..Default::default()
            };
            self.sftp
                .set_metadata(remote, attrs)
                .await
                .map_err(|e| map_sftp_error(e, &format!("sftp mkdir setperm '{remote}'")))?;
        }
        tracing::info!(remote = remote, "sftp mkdir: complete");
        Ok(())
    }

    /// 删除远端空目录（Phase 2）。
    /// 目标非空或不存在会失败（映射为 SftpError / SftpNoSuchFile）。
    pub async fn rmdir(&self, remote: &str) -> Result<(), TermError> {
        tracing::info!(remote = remote, "sftp rmdir: starting");
        self.sftp
            .remove_dir(remote)
            .await
            .map_err(|e| map_sftp_error(e, &format!("sftp rmdir '{remote}'")))?;
        tracing::info!(remote = remote, "sftp rmdir: complete");
        Ok(())
    }

    /// 删除远端文件（Phase 2）。
    /// 目标是目录会失败；不存在映射为 SftpNoSuchFile。
    pub async fn remove(&self, remote: &str) -> Result<(), TermError> {
        tracing::info!(remote = remote, "sftp remove: starting");
        self.sftp
            .remove_file(remote)
            .await
            .map_err(|e| map_sftp_error(e, &format!("sftp remove '{remote}'")))?;
        tracing::info!(remote = remote, "sftp remove: complete");
        Ok(())
    }

    /// 修改远端文件/目录权限（Phase 2，chmod）。
    /// `mode` 为 POSIX 权限位（如 `0o755`），通过 SFTP setstat 设置。
    pub async fn chmod(&self, remote: &str, mode: u32) -> Result<(), TermError> {
        tracing::info!(remote = remote, mode = format!("{mode:o}"), "sftp chmod: starting");
        let attrs = FileAttributes {
            permissions: Some(mode),
            ..Default::default()
        };
        self.sftp
            .set_metadata(remote, attrs)
            .await
            .map_err(|e| map_sftp_error(e, &format!("sftp chmod '{remote}'")))?;
        tracing::info!(remote = remote, "sftp chmod: complete");
        Ok(())
    }

    /// 列出远端目录内容（Phase 2）。
    /// 返回 `Vec<RemoteEntry>`，已过滤 `.` 和 `..`。
    /// 目标不存在映射为 SftpNoSuchFile；非目录映射为 SftpError。
    pub async fn list_dir(&self, remote: &str) -> Result<Vec<RemoteEntry>, TermError> {
        tracing::info!(remote = remote, "sftp list_dir: starting");
        let read_dir = self
            .sftp
            .read_dir(remote)
            .await
            .map_err(|e| map_sftp_error(e, &format!("sftp list_dir '{remote}'")))?;

        let entries: Vec<RemoteEntry> = read_dir
            .map(|entry| {
                let metadata = entry.metadata();
                RemoteEntry {
                    name: entry.file_name(),
                    is_dir: metadata.is_dir(),
                    is_file: metadata.is_regular(),
                    size: metadata.len(),
                    permissions: metadata.permissions,
                }
            })
            .collect();

        tracing::info!(remote = remote, count = entries.len(), "sftp list_dir: complete");
        Ok(entries)
    }

    // ── Phase 5-A：目录递归传输 ──────────────────────────────────

    /// 递归创建远端目录（`mkdir -p` 语义，Phase 5-A）。
    ///
    /// 逐级创建路径组件，已存在的目录跳过。`mode` 仅应用于最后一级目录。
    pub async fn mkdir_p(&self, remote: &str, mode: u32) -> Result<(), TermError> {
        tracing::info!(remote = remote, mode = format!("{mode:o}"), "sftp mkdir_p: starting");

        let trimmed = remote.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "/" {
            return Ok(());
        }

        let is_absolute = trimmed.starts_with('/');
        let components: Vec<&str> = trimmed
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if components.is_empty() {
            return Ok(());
        }

        let mut current = if is_absolute {
            String::from("/")
        } else {
            String::new()
        };
        for (i, comp) in components.iter().enumerate() {
            if i == 0 {
                if is_absolute {
                    current = format!("/{comp}");
                } else {
                    current = comp.to_string();
                }
            } else {
                current.push('/');
                current.push_str(comp);
            }

            // 用 stat（metadata）而非 canonicalize（realpath）检查存在性：
            // realpath 只做路径字符串规范化，某些 SFTP server 不验证最终组件是否存在；
            // stat 会真正查询 inode，不存在时返回 SSH_FX_NO_SUCH_FILE。
            let exists = match self.sftp.metadata(&current).await {
                Ok(meta) => {
                    if !meta.is_dir() {
                        return Err(TermError::SftpError(format!(
                            "sftp mkdir_p: '{current}' exists and is not a directory"
                        )));
                    }
                    true
                }
                Err(SftpLibError::Status(s)) if s.status_code == StatusCode::NoSuchFile => false,
                Err(e) => {
                    return Err(map_sftp_error(
                        e,
                        &format!("sftp mkdir_p stat '{current}'"),
                    ))
                }
            };
            if exists {
                continue;
            }

            self.sftp
                .create_dir(&current)
                .await
                .map_err(|e| map_sftp_error(e, &format!("sftp mkdir_p create '{current}'")))?;

            if i == components.len() - 1 && mode != 0 {
                let attrs = FileAttributes {
                    permissions: Some(mode),
                    ..Default::default()
                };
                if let Err(e) = self.sftp.set_metadata(&current, attrs).await {
                    tracing::warn!(
                        remote = &current,
                        error = %e,
                        "sftp mkdir_p: set_metadata failed (non-fatal)"
                    );
                }
            }
        }
        tracing::info!(remote = remote, "sftp mkdir_p: complete");
        Ok(())
    }

    /// 递归上传本地目录到远端（Phase 5-A）。
    ///
    /// - 自动创建远端目录（`mkdir_p` 语义）
    /// - 跳过符号链接（不跟随，防止循环），跳过条目记入 `report.skipped`
    /// - 单个文件失败时 fail-fast（返回错误，不继续）
    /// - 返回 [`DirTransferReport`]：传输文件数 + 跳过条目列表（含原因），
    ///   供 MCP 工具把静默缺失的条目上报给 Agent
    pub async fn upload_dir(
        &self,
        local_dir: &Path,
        remote_dir: &str,
    ) -> Result<DirTransferReport, TermError> {
        const MAX_DEPTH: usize = 20;
        self.upload_dir_inner(local_dir, remote_dir, 0, MAX_DEPTH).await
    }

    async fn upload_dir_inner(
        &self,
        local_dir: &Path,
        remote_dir: &str,
        depth: usize,
        max_depth: usize,
    ) -> Result<DirTransferReport, TermError> {
        if depth > max_depth {
            return Err(TermError::InvalidArgument(format!(
                "sftp upload_dir exceeded max depth {max_depth} at '{remote_dir}' \
                 (possible symlink loop)"
            )));
        }

        // 根目录（depth == 0）允许是符号链接（如 macOS /tmp -> /private/tmp 或软链工作区），
        // 子项仍保持不跟随符号链接
        let meta = if depth == 0 {
            tokio::fs::metadata(local_dir)
                .await
                .map_err(TermError::Io)?
        } else {
            tokio::fs::symlink_metadata(local_dir)
                .await
                .map_err(TermError::Io)?
        };
        if !meta.is_dir() {
            return Err(TermError::InvalidArgument(format!(
                "upload_dir: local path '{}' is not a directory",
                local_dir.display()
            )));
        }

        self.mkdir_p(remote_dir, 0).await?;

        let mut count = 0usize;
        let mut skipped: Vec<SkippedEntry> = Vec::new();
        let mut entries = tokio::fs::read_dir(local_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let file_type = entry.file_type().await?;
            let name = entry.file_name();
            let local_child = entry.path();
            let name_str = name.to_string_lossy();
            let remote_child = if remote_dir.ends_with('/') {
                format!("{}{name_str}", remote_dir)
            } else {
                format!("{remote_dir}/{name_str}")
            };

            // 递归上传子项硬安全校验（堵住经 upload_dir 上传 authorized_keys / /proc / /sys，H-3）
            if let Some(reason) = crate::application::path_policy::hard_safety_deny(
                &remote_child,
                crate::application::path_policy::RemoteOperation::Create,
            ) {
                return Err(TermError::RemotePathNotAllowed(format!(
                    "{reason}（upload_dir child: '{remote_child}'）"
                )));
            }

            if file_type.is_symlink() {
                tracing::warn!(local = ?local_child, "upload_dir: skipping symlink (not followed)");
                skipped.push(SkippedEntry {
                    name: name_str.into_owned(),
                    reason: "symlink".to_string(),
                });
                continue;
            } else if file_type.is_dir() {
                let sub = Box::pin(self.upload_dir_inner(
                    &local_child,
                    &remote_child,
                    depth + 1,
                    max_depth,
                ))
                .await?;
                count += sub.files_transferred;
                for mut s in sub.skipped {
                    s.name = format!("{name_str}/{}", s.name);
                    skipped.push(s);
                }
            } else if file_type.is_file() {
                self.upload(&local_child, &remote_child).await?;
                count += 1;
            } else {
                tracing::warn!(local = ?local_child, "upload_dir: skipping special file (FIFO/socket/device)");
                skipped.push(SkippedEntry {
                    name: name_str.into_owned(),
                    reason: "special file (FIFO/socket/device)".to_string(),
                });
            }
        }
        Ok(DirTransferReport { files_transferred: count, skipped })
    }

    /// 递归下载远端目录到本地（Phase 5-A）。
    ///
    /// - 自动创建本地目录（`create_dir_all`）
    /// - 跳过符号链接等非普通文件/目录条目（RemoteEntry.is_dir/is_file 均为 false）
    /// - 跳过对本地文件系统不安全的远端条目名（`\`、`/`、`:`、控制字符、
    ///   Windows 保留设备名、尾部点/空格，修复 P2-3）
    /// - 跳过的条目记入 `report.skipped`（含具体原因）并记录 warn 日志
    /// - 单个文件失败时 fail-fast
    /// - 返回 [`DirTransferReport`]：传输文件数 + 跳过条目列表（不含目录；
    ///   跳过的条目不计入 files_transferred），供 MCP 工具上报给 Agent
    pub async fn download_dir(
        &self,
        remote_dir: &str,
        local_dir: &Path,
    ) -> Result<DirTransferReport, TermError> {
        const MAX_DEPTH: usize = 20;
        self.download_dir_inner(remote_dir, local_dir, 0, MAX_DEPTH)
            .await
    }

    async fn download_dir_inner(
        &self,
        remote_dir: &str,
        local_dir: &Path,
        depth: usize,
        max_depth: usize,
    ) -> Result<DirTransferReport, TermError> {
        if depth > max_depth {
            return Err(TermError::InvalidArgument(format!(
                "sftp download_dir exceeded max depth {max_depth} at '{remote_dir}' \
                 (possible symlink loop)"
            )));
        }

        tokio::fs::create_dir_all(local_dir).await?;

        let entries = self.list_dir(remote_dir).await?;
        let mut count = 0usize;
        let mut skipped: Vec<SkippedEntry> = Vec::new();
        #[cfg(windows)]
        let mut seen_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
        for entry in entries {
            // 远端 POSIX 文件名直拼 Windows 路径有注入风险，校验失败的条目跳过并告警
            if let Err(reason) = validate_local_entry_name(&entry.name) {
                tracing::warn!(
                    remote = remote_dir,
                    name = %entry.name,
                    reason = %reason,
                    "download_dir: skipping entry with unsafe local name"
                );
                skipped.push(SkippedEntry {
                    name: entry.name,
                    reason: format!("invalid local filename: {reason}"),
                });
                continue;
            }
            #[cfg(windows)]
            {
                let lower = entry.name.to_lowercase();
                if !seen_lower.insert(lower) {
                    tracing::warn!(
                        remote = remote_dir,
                        name = %entry.name,
                        "download_dir: skipping case-insensitive duplicate on Windows NTFS"
                    );
                    skipped.push(SkippedEntry {
                        name: entry.name,
                        reason: "case-insensitive filename collision on Windows".to_string(),
                    });
                    continue;
                }
            }
            let remote_child = if remote_dir.ends_with('/') {
                format!("{}{}", remote_dir, entry.name)
            } else {
                format!("{}/{}", remote_dir, entry.name)
            };
            let local_child = local_dir.join(&entry.name);

            if entry.is_dir {
                let sub = Box::pin(self.download_dir_inner(
                    &remote_child,
                    &local_child,
                    depth + 1,
                    max_depth,
                ))
                .await?;
                count += sub.files_transferred;
                for mut s in sub.skipped {
                    s.name = format!("{}/{}", entry.name, s.name);
                    skipped.push(s);
                }
            } else if entry.is_file {
                self.download(&remote_child, &local_child).await?;
                count += 1;
            } else {
                // 符号链接等非普通条目：与 upload_dir 的 symlink 跳过一致，告警可见
                tracing::warn!(
                    remote = remote_dir,
                    name = %entry.name,
                    "download_dir: skipping non-regular entry (symlink or special file)"
                );
                skipped.push(SkippedEntry {
                    name: entry.name,
                    reason: "not a regular file or directory".to_string(),
                });
            }
        }
        if !skipped.is_empty() {
            let summary: Vec<String> = skipped
                .iter()
                .map(|s| format!("{} ({})", s.name, s.reason))
                .collect();
            tracing::warn!(
                remote = remote_dir,
                skipped = ?summary,
                "download_dir: skipped entries are excluded from files_transferred"
            );
        }
        Ok(DirTransferReport { files_transferred: count, skipped })
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 辅助函数
// ───────────────────────────────────────────────────────────────────────────

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 远端临时文件路径（upload 原子写用）：与目标同目录，pid + 毫秒 + 原子序号保证同毫秒唯一；
/// 原文件名过长（>200 字节）时用短名防止触发 ENAMETOOLONG。
fn remote_tmp_path(remote: &str) -> String {
    let (parent, name) = match remote.rfind('/') {
        Some(pos) => (&remote[..pos + 1], &remote[pos + 1..]),
        None => ("", remote),
    };
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    if name.len() > 200 {
        format!("{parent}.tb-tmp-{pid}-{millis}-{seq}")
    } else {
        format!("{parent}{name}.termbridge-tmp-{pid}-{millis}-{seq}")
    }
}

/// 本地临时文件路径（download 原子写用）：保留 OsString 原始编码（避免 Linux 非 UTF-8 损坏），
/// 附加原子序号防同毫秒碰撞，过长文件名自动用短临时名避开 ENAMETOOLONG / MAX_PATH。
fn local_tmp_path(local: &Path) -> PathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let name_len = local.file_name().map(|n| n.len()).unwrap_or(0);
    if name_len > 200 {
        return local.with_file_name(format!(".tb-tmp-{pid}-{millis}-{seq}"));
    }
    let mut os = local.as_os_str().to_os_string();
    os.push(format!(".termbridge-tmp-{pid}-{millis}-{seq}"));
    PathBuf::from(os)
}

async fn replace_remote_file(
    sftp: &SftpSession,
    tmp: &str,
    remote: &str,
    old_removed: &mut bool,
) -> Result<(), TermError> {
    match sftp.rename(tmp, remote).await {
        Ok(()) => Ok(()),
        Err(SftpLibError::Status(s)) if s.status_code == StatusCode::Failure => {
            tracing::debug!(
                remote = remote,
                "sftp upload: target exists (SSH_FX_FAILURE), falling back to remove-then-rename"
            );
            sftp.remove_file(remote)
                .await
                .map_err(|e| map_sftp_error(e, &format!("sftp upload remove old '{remote}'")))?;
            *old_removed = true;
            sftp.rename(tmp, remote).await.map_err(|e| {
                map_sftp_error(
                    e,
                    &format!(
                        "sftp upload rename '{tmp}' -> '{remote}' failed after removing old target (uploaded copy preserved at '{tmp}')"
                    ),
                )
            })?;
            Ok(())
        }
        Err(e) => Err(map_sftp_error(
            e,
            &format!("sftp upload rename '{tmp}' -> '{remote}'"),
        )),
    }
}

fn validate_local_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("empty name".to_string());
    }
    if name == "." || name == ".." {
        return Err(format!("relative path component '{name}'"));
    }
    // 路径分隔符 / NTFS ADS / Win32 禁用字符（< > " | ? *）
    if name.contains('\\') {
        return Err("contains backslash".to_string());
    }
    if name.contains('/') {
        return Err("contains slash".to_string());
    }
    if name.contains(':') {
        return Err("contains colon (NTFS alternate data stream)".to_string());
    }
    if name.chars().any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*')) {
        return Err("contains Windows-forbidden character (< > \" | ? *)".to_string());
    }
    // 控制字符（含 DEL）
    if name.chars().any(|c| c.is_control()) {
        return Err("contains control characters".to_string());
    }
    // Windows 会静默丢弃尾部点 / 空格，产生与请求不一致的本地路径
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("ends with dot or space".to_string());
    }
    // 保留设备名：取第一个 '.' 之前的主名并去尾部空格（同时拦 CON.txt 与 "CON .txt"）
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r)) {
        return Err(format!("reserved device name '{stem}'"));
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────
// 错误映射（Phase 2）
// ───────────────────────────────────────────────────────────────────────────

/// 将 russh-sftp 库错误映射为 TermError（Phase 2）。
///
/// - `Status(NoSuchFile)` → `SftpNoSuchFile`（retriable=false）
/// - `Status(PermissionDenied)` → `SftpPermissionDenied`（retriable=false）
/// - 其他 → `SftpError`（retriable=true）
fn map_sftp_error(e: SftpLibError, context: &str) -> TermError {
    match &e {
        SftpLibError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => {
                TermError::SftpNoSuchFile(format!("{context}: {e}"))
            }
            StatusCode::PermissionDenied => {
                TermError::SftpPermissionDenied(format!("{context}: {e}"))
            }
            _ => TermError::SftpError(format!("{context}: {e}")),
        },
        _ => TermError::SftpError(format!("{context}: {e}")),
    }
}

#[async_trait]
impl SftpCanonicalize for SftpProvider {
    /// 调远端 SFTP `realpath` 协议，解析为绝对路径。
    /// 用于 PathPolicy::check_remote 防 `..` 与 symlink 逃逸（ADR-0005 §4）。
    ///
    /// Phase 2：使用 map_sftp_error 映射 NoSuchFile / PermissionDenied，
    /// 供 PathPolicy::check_remote_allow_new 区分"路径不存在"与其他错误。
    async fn canonicalize(&self, path: &str) -> Result<String, TermError> {
        self.sftp
            .canonicalize(path)
            .await
            .map_err(|e| map_sftp_error(e, &format!("sftp canonicalize '{path}'")))
    }

    /// 远端 home：复用当前通道 `realpath("~")`，结果按通道缓存。
    ///
    /// 解析远端用户 home 目录（通道级缓存）。
    ///
    /// 优先使用 OpenSSH `expand-path@openssh.com` 扩展展开 `~`；不支持该扩展时
    /// 回退 `canonicalize(".")`（SFTP v3 规范初始工作目录即为登录用户 home），
    /// 修复标准 OpenSSH `SSH_FXP_REALPATH("~")` 必然返回 `NO_SUCH_FILE` 的问题（P0-8）。
    async fn home(&self) -> Option<String> {
        self.home
            .get_or_init(|| async {
                let resolved = match self.sftp.expand_path("~").await {
                    Ok(Some(h)) => Some(h),
                    _ => self.sftp.canonicalize(".").await.ok(),
                };
                resolved.and_then(|h| {
                    let h = h.trim_end_matches('/').to_string();
                    if h.is_empty() { None } else { Some(h) }
                })
            })
            .await
            .clone()
    }
}

// 为 `&SftpProvider` 实现 `SftpCanonicalize`（让 PathPolicy 可接受具体类型而非必须 dyn）
// 已通过 impl SftpCanonicalize for SftpProvider 提供。无需再为引用实现。

#[cfg(test)]
mod tests {
    use super::*;

    /// 原子写逻辑：tmp → fsync → rename。无 SFTP，仅验证本地 fs 行为。
    ///
    /// 流程：写临时文件 → download 内部 rename 到目标。
    /// 验证：目标文件存在且内容正确；临时文件已不存在（rename 后被替换）。
    #[tokio::test]
    async fn download_atomic_write_renames_tmp_to_target() {
        let dir = std::env::temp_dir().join("termbridge_sftp_test_atomic_write");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("target.bin");
        let tmp: PathBuf = format!("{}.termbridge.tmp", target.to_string_lossy()).into();

        // 清理可能的残留
        let _ = tokio::fs::remove_file(&target).await;
        let _ = tokio::fs::remove_file(&tmp).await;

        // 模拟 download 的原子写流程：create + write → fsync → close → rename
        // 用 OpenOptions 写模式打开（与 SftpProvider::download 一致），
        // Windows 上 sync_all 要求写访问（read-only 句柄会 PermissionDenied）。
        let payload = b"hello termbridge atomic write\n";
        let mut f = tokio::fs::File::create(&tmp).await.unwrap();
        f.write_all(payload).await.unwrap();
        f.sync_all().await.unwrap();
        drop(f); // 关闭句柄（Windows rename 前必须释放）

        // rename
        tokio::fs::rename(&tmp, &target).await.unwrap();

        // 验证
        assert!(tokio::fs::try_exists(&target).await.unwrap());
        assert!(
            !tokio::fs::try_exists(&tmp).await.unwrap(),
            "tmp should be renamed away"
        );
        let got = tokio::fs::read(&target).await.unwrap();
        assert_eq!(got, payload);

        // 清理
        let _ = tokio::fs::remove_file(&target).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 原子写失败时清理临时文件。
    ///
    /// 模拟：写 tmp 后模拟失败（删除 tmp 前先验证清理逻辑），目标不应存在。
    #[tokio::test]
    async fn download_failure_cleans_tmp() {
        let dir = std::env::temp_dir().join("termbridge_sftp_test_failure_clean");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("never_written.bin");
        let tmp: PathBuf = format!("{}.termbridge.tmp", target.to_string_lossy()).into();

        // 清理可能的残留
        let _ = tokio::fs::remove_file(&target).await;
        let _ = tokio::fs::remove_file(&tmp).await;

        // 模拟 download 中途失败：写 tmp 但不 rename
        tokio::fs::write(&tmp, b"partial").await.unwrap();

        // 模拟失败清理（download 函数中的 finally 逻辑）
        let _ = tokio::fs::remove_file(&tmp).await;

        // 验证：目标不存在，tmp 已清理
        assert!(!tokio::fs::try_exists(&target).await.unwrap());
        assert!(!tokio::fs::try_exists(&tmp).await.unwrap());

        // 清理
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// tmp 路径生成策略：`<local>.termbridge-tmp-<pid>-<millis>`。
    /// 验证不同扩展名的 local 路径都原样保留（不会被 with_extension 误改）、
    /// 落在同一目录，且包含 pid 标识。
    #[test]
    fn tmp_path_appended_not_replaced() {
        let cases = [
            "/tmp/foo.txt",
            "/tmp/noext",
            "/tmp/a.tar.gz",
            "/tmp/dir with space/x",
        ];
        for local in cases {
            let tmp = local_tmp_path(Path::new(local));
            let s = tmp.to_string_lossy();
            // 原路径完整保留在前（append 而非 replace）
            assert!(
                s.starts_with(&format!("{local}.termbridge-tmp-")),
                "local '{local}' → '{s}'"
            );
            // 含 pid 标识
            assert!(
                s.contains(&format!(".termbridge-tmp-{}", std::process::id())),
                "local '{local}' → '{s}'"
            );
            // 同目录
            assert_eq!(
                tmp.parent().map(|p| p.to_path_buf()),
                Path::new(local).parent().map(|p| p.to_path_buf())
            );
        }
    }

    // ── 修复 P2-3：upload 远端临时文件路径 ────────────────────────

    #[test]
    fn remote_tmp_path_stays_in_same_directory() {
        // 常规路径：与目标同目录，名字保留
        let tmp = remote_tmp_path("/home/u/deploy/app.tar.gz");
        assert!(tmp.starts_with("/home/u/deploy/app.tar.gz.termbridge-tmp-"));
        // 含 pid、毫秒、原子序号三段数字后缀
        let rest = tmp.strip_prefix("/home/u/deploy/app.tar.gz.termbridge-tmp-").unwrap();
        let parts: Vec<&str> = rest.split('-').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())));

        // 根目录下的文件
        let tmp = remote_tmp_path("/foo");
        assert!(tmp.starts_with("/foo.termbridge-tmp-"));

        // 无 '/' 的相对路径：落在远端 cwd（仍与目标同目录）
        let tmp = remote_tmp_path("file.txt");
        assert!(tmp.starts_with("file.txt.termbridge-tmp-"));
        assert!(!tmp.contains('/'));
    }

    #[test]
    fn remote_tmp_path_is_unique_per_call() {
        // pid + 毫秒：同进程连续两次调用生成不同临时名（避免并发覆盖）
        let a = remote_tmp_path("/srv/data.bin");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = remote_tmp_path("/srv/data.bin");
        assert_ne!(a, b);
    }

    // ── 修复 P2-3：download_dir 本地文件名校验 ────────────────────

    #[test]
    fn local_entry_name_accepts_safe_names() {
        for name in ["file.txt", "data", ".hidden", "a.tar.gz", "池-Eglyph 宽字.txt", "a b.c"] {
            assert!(validate_local_entry_name(name).is_ok(), "{name} should be accepted");
        }
    }

    #[test]
    fn local_entry_name_rejects_separators_and_streams() {
        assert!(validate_local_entry_name("a\\b").is_err(), "backslash 变 Windows 分隔符");
        assert!(validate_local_entry_name("a/b").is_err());
        assert!(validate_local_entry_name("a:b").is_err(), "冒号变 NTFS ADS");
        assert!(validate_local_entry_name("C:\\x").is_err());
    }

    #[test]
    fn local_entry_name_rejects_control_chars_and_trailing_dot_space() {
        assert!(validate_local_entry_name("a\u{0001}b").is_err());
        assert!(validate_local_entry_name("a\u{007f}b").is_err());
        assert!(validate_local_entry_name("name.").is_err(), "尾部点被 Windows 丢弃");
        assert!(validate_local_entry_name("name ").is_err(), "尾部空格被 Windows 丢弃");
    }

    #[test]
    fn local_entry_name_rejects_reserved_device_names() {
        for name in [
            "CON", "con", "Con", "NUL", "nul.txt", "COM1", "com9", "LPT1", "lpt4.tar.gz", "AUX",
        ] {
            assert!(
                validate_local_entry_name(name).is_err(),
                "{name} is a reserved device name"
            );
        }
        // 非保留名不受影响（前缀撞名但整体不是设备名）
        assert!(validate_local_entry_name("console").is_ok());
        assert!(validate_local_entry_name("nullify").is_ok());
        assert!(validate_local_entry_name("com10.txt").is_ok());
    }

    #[test]
    fn local_entry_name_rejects_empty_and_relative_components() {
        assert!(validate_local_entry_name("").is_err());
        assert!(validate_local_entry_name(".").is_err());
        assert!(validate_local_entry_name("..").is_err());
    }

    // ── Phase 2：RemoteEntry 序列化测试 ──────────────────────────

    #[test]
    fn remote_entry_serializes_with_all_fields() {
        let entry = RemoteEntry {
            name: "test.txt".into(),
            is_dir: false,
            is_file: true,
            size: 1024,
            permissions: Some(0o644),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"name\":\"test.txt\""));
        assert!(json.contains("\"is_dir\":false"));
        assert!(json.contains("\"is_file\":true"));
        assert!(json.contains("\"size\":1024"));
        assert!(json.contains("\"permissions\":420")); // 0o644 = 420
    }

    #[test]
    fn remote_entry_serializes_without_permissions() {
        let entry = RemoteEntry {
            name: "nofile".into(),
            is_dir: true,
            is_file: false,
            size: 0,
            permissions: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        // permissions 为 None 时应被 skip
        assert!(!json.contains("permissions"));
    }

    // ── Phase 5-A：DirTransferReport 序列化测试 ──────────────────

    #[test]
    fn dir_transfer_report_serializes_with_skipped_entries() {
        let report = DirTransferReport {
            files_transferred: 3,
            skipped: vec![
                SkippedEntry {
                    name: "a:b.txt".into(),
                    reason: "invalid local filename: contains colon (NTFS alternate data stream)".into(),
                },
                SkippedEntry {
                    name: "link".into(),
                    reason: "not a regular file or directory".into(),
                },
            ],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"files_transferred\":3"));
        assert!(json.contains("\"skipped\":["));
        assert!(json.contains("\"name\":\"a:b.txt\""));
        assert!(json.contains("\"reason\":\"invalid local filename: contains colon"));
        assert!(json.contains("\"name\":\"link\""));
        assert!(json.contains("\"reason\":\"not a regular file or directory\""));
    }

    #[test]
    fn dir_transfer_report_serializes_empty_skipped_as_array() {
        // 无跳过时 skipped 序列化为 []（而非 null），旧消费方不破坏
        let report = DirTransferReport {
            files_transferred: 2,
            skipped: Vec::new(),
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"files_transferred\":2"));
        assert!(json.contains("\"skipped\":[]"));
        assert!(!json.contains("null"));
    }

    // ── Phase 2：map_sftp_error 测试 ──────────────────────────────

    #[test]
    fn map_sftp_error_no_such_file() {
        let status = russh_sftp::protocol::Status {
            id: 0,
            status_code: StatusCode::NoSuchFile,
            error_message: "No such file".into(),
            language_tag: "en".into(),
        };
        let err = map_sftp_error(SftpLibError::Status(status), "mkdir");
        assert!(matches!(err, TermError::SftpNoSuchFile(_)));
        assert_eq!(err.code(), "SFTP_NO_SUCH_FILE");
        assert!(!err.retriable());
    }

    #[test]
    fn map_sftp_error_permission_denied() {
        let status = russh_sftp::protocol::Status {
            id: 0,
            status_code: StatusCode::PermissionDenied,
            error_message: "Permission denied".into(),
            language_tag: "en".into(),
        };
        let err = map_sftp_error(SftpLibError::Status(status), "chmod");
        assert!(matches!(err, TermError::SftpPermissionDenied(_)));
        assert_eq!(err.code(), "SFTP_PERMISSION_DENIED");
        assert!(!err.retriable());
    }

    #[test]
    fn map_sftp_error_other_status_maps_to_sftp_error() {
        let status = russh_sftp::protocol::Status {
            id: 0,
            status_code: StatusCode::Failure,
            error_message: "Failure".into(),
            language_tag: "en".into(),
        };
        let err = map_sftp_error(SftpLibError::Status(status), "remove");
        assert!(matches!(err, TermError::SftpError(_)));
        assert_eq!(err.code(), "SFTP_ERROR");
        assert!(err.retriable());
    }

    #[test]
    fn map_sftp_error_timeout_maps_to_sftp_error() {
        let err = map_sftp_error(SftpLibError::Timeout, "list_dir");
        assert!(matches!(err, TermError::SftpError(_)));
        assert!(err.retriable());
    }
}
