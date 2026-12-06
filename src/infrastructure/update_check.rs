//! 更新检查（借鉴 chrome-devtools-mcp 的 update-check 机制）：
//! - 启动时同步读本地缓存，若缓存记录的最新版本 > 当前版本 → stderr 提示（仅提示，不自动安装）
//! - 缓存超过 24h 或缺失 → 先占位刷新检查时间（防并发重复请求），再后台线程异步查询
//!   GitHub Releases API 刷新缓存；网络/解析任何异常静默，24h 后重试
//! - 环境变量 `TERMBRIDGE_NO_UPDATE_CHECK` 可整体关闭
//!
//! 与 chrome-devtools-mcp 的对应关系：
//!   npm registry 发布版本  →  GitHub Releases tag（vX.Y.Z）
//!   ~/.cache/chrome-devtools-mcp/latest.json → dirs::cache_dir()/termbridge/update-check.json
//!   detached 子进程异步刷新 → 后台 std::thread（同进程 fire-and-forget）
//!   console.warn + CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS → stderr 提示 + TERMBRIDGE_NO_UPDATE_CHECK

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 与 chrome-devtools-mcp 的 CHROME_DEVTOOLS_MCP_NO_UPDATE_CHECKS 对应
const UPDATE_CHECK_ENV: &str = "TERMBRIDGE_NO_UPDATE_CHECK";
const REPO_OWNER: &str = "summerxzp";
const REPO_NAME: &str = "TermBridge";
const CACHE_FILE: &str = "update-check.json";
/// 检查频率上限：24h 内不再发起网络请求（同 chrome-devtools-mcp）
const THROTTLE_SECS: u64 = 24 * 60 * 60;
/// 临时占位/网络失败退避窗口：1h 后允许重试（避免一次离线启动锁死 24h）
const RETRY_BACKOFF_SECS: u64 = 60 * 60;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 当前二进制的安装渠道（用于给出精准的升级命令）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    /// 通过 `npx -y @summerxzp/termbridge-mcp@latest` 临时缓存运行
    Npx,
    /// 通过 `npm install -g @summerxzp/termbridge-mcp` 安装
    NpmGlobal,
    /// 本地源码构建（`target/debug` 或 `target/release`）
    SourceBuild,
    /// 独立安装包（`install.sh` / `install.ps1` / GitHub Releases 手动解压）
    Standalone,
}

impl InstallMethod {
    /// 根据环境变量与可执行文件路径自动探测安装渠道。
    pub fn detect() -> Self {
        let exe_str = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let is_npm_env = std::env::var("TERMBRIDGE_INSTALL_METHOD")
            .is_ok_and(|v| v.eq_ignore_ascii_case("npm"));
        Self::detect_from(&exe_str, is_npm_env)
    }

    fn detect_from(exe_path_slash: &str, is_npm_env: bool) -> Self {
        if exe_path_slash.contains("/_npx/") || exe_path_slash.contains("_npx") {
            return Self::Npx;
        }
        if is_npm_env || exe_path_slash.contains("/node_modules/@summerxzp/") {
            return Self::NpmGlobal;
        }
        if exe_path_slash.contains("/target/debug/") || exe_path_slash.contains("/target/release/") {
            return Self::SourceBuild;
        }
        Self::Standalone
    }

    /// 面向人类用户的精准升级命令。
    pub fn upgrade_command(self) -> &'static str {
        match self {
            Self::Npx => "npx -y @summerxzp/termbridge-mcp@latest",
            Self::NpmGlobal => "npm install -g @summerxzp/termbridge-mcp@latest",
            Self::SourceBuild => "git pull && cargo build --release -p termbridge -p termbridge-auth-helper --bins",
            Self::Standalone => {
                #[cfg(windows)]
                {
                    "irm https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.ps1 | iex"
                }
                #[cfg(not(windows))]
                {
                    "curl -fsSL https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.sh | sh"
                }
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Npx => "npx",
            Self::NpmGlobal => "npm (global)",
            Self::SourceBuild => "source build",
            Self::Standalone => "standalone release",
        }
    }
}

/// 主动在线版本检查结果（供 `termbridge doctor` 与 `termbridge update` 使用）。
#[derive(Debug, Clone)]
pub struct LiveVersionCheck {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
    pub install_method: InstallMethod,
}

#[derive(Serialize, Deserialize)]
struct UpdateCache {
    /// 已知的最新版本（来自 GitHub Releases tag，去掉前导 v）
    version: String,
    /// 上次成功（或占位）检查的 unix 时间戳，用于 24h 限频
    checked_at_unix: u64,
}

pub fn is_disabled() -> bool {
    std::env::var(UPDATE_CHECK_ENV).is_ok_and(|v| !v.is_empty())
}

/// 启动时检查更新（适用于长驻进程 `termbridge-mcp`）。
///
/// 非阻塞：同步读缓存并提示；超过 24h 时后台线程异步查 GitHub Releases 刷新缓存。
/// 占位时间戳使用 1h 退避而非 24h，避免一次离线启动把检测锁死一整天。
pub fn check_for_updates() {
    if is_disabled() {
        tracing::debug!("update check disabled by {UPDATE_CHECK_ENV}");
        return;
    }
    let method = InstallMethod::detect();
    // npx -y @summerxzp/termbridge-mcp@latest 每次由 npm 解析版本，避免额外噪声
    if method == InstallMethod::Npx {
        tracing::debug!("update check skipped under npx cache");
        return;
    }
    let Some(path) = cache_path() else {
        tracing::debug!("update check: no cache dir available");
        return;
    };
    let cache = read_cache(&path);

    // 1) 同步提示：缓存记录的最新版本 > 当前版本（仅提示，不自动安装）
    if let Some(c) = cache.as_ref() {
        if is_newer(&c.version, CURRENT_VERSION) {
            print_stderr_notice(&c.version, method);
        }
    }

    // 2) 限频：24h 内已检查过则跳过
    let now = now_unix();
    let stale = cache
        .as_ref()
        .is_none_or(|c| now.saturating_sub(c.checked_at_unix) >= THROTTLE_SECS);
    if !stale {
        return;
    }

    // 3) 先写短退避占位时间戳（1h 后可重试）：既防多进程并发重复请求，
    //    又避免离线失败一次锁死 24h；成功后写完整 24h 时间戳。
    let backoff_ts = now.saturating_sub(THROTTLE_SECS.saturating_sub(RETRY_BACKOFF_SECS));
    write_cache_at(
        &path,
        cache.map_or_else(|| CURRENT_VERSION.to_string(), |c| c.version),
        backoff_ts,
    );

    // 后台线程异步查询 GitHub，结果写回缓存 → 下次启动生效
    std::thread::spawn(move || match fetch_latest_version_with_timeout(FETCH_TIMEOUT) {
        Ok(latest) => write_cache(&path, latest),
        Err(e) => tracing::debug!("update check refresh failed (retry in 1h): {e}"),
    });
}

/// 仅读本地缓存提示更新（适用于短命 CLI 子命令）。
///
/// 短命进程若 spawn 后台线程查询会在几十毫秒内被进程退出直接杀掉，反而浪费退避窗口；
/// 因此普通 CLI 子命令只读已有缓存做提示，刷新由长驻 `termbridge-mcp` 或显式 `doctor`/`update` 完成。
pub fn check_for_updates_cached_only() {
    if is_disabled() {
        return;
    }
    let method = InstallMethod::detect();
    if method == InstallMethod::Npx {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    if let Some(c) = read_cache(&path) {
        if is_newer(&c.version, CURRENT_VERSION) {
            print_stderr_notice(&c.version, method);
        }
    }
}

/// 读取本地缓存生成面向 MCP `ServerInfo::instructions` 的简短更新提示（纯本地读，零网络延迟）。
///
/// MCP 宿主通常隐藏子进程 `stderr`，因此在 `ServerInfo::instructions` 中附带轻量提示，
/// 让 Agent 也能感知新版本并在合适时机提醒用户。
pub fn cached_update_notice() -> Option<String> {
    if is_disabled() {
        return None;
    }
    let method = InstallMethod::detect();
    if method == InstallMethod::Npx {
        return None;
    }
    let path = cache_path()?;
    cached_update_notice_from(&path, CURRENT_VERSION, method)
}

fn cached_update_notice_from(
    path: &Path,
    current: &str,
    method: InstallMethod,
) -> Option<String> {
    let cache = read_cache(path)?;
    if !is_newer(&cache.version, current) {
        return None;
    }
    Some(format!(
        "Note: TermBridge update available (v{current} -> v{}); user can upgrade via `{}` and then run `termbridge skill install`.",
        cache.version,
        method.upgrade_command(),
    ))
}

/// 主动在线检查 GitHub Releases 最新版本，并顺手刷新本地缓存（供 `termbridge doctor` / `termbridge update`）。
pub fn check_latest_live(timeout: Duration) -> Result<LiveVersionCheck, String> {
    let latest = fetch_latest_version_with_timeout(timeout).map_err(|e| e.to_string())?;
    if let Some(path) = cache_path() {
        write_cache(&path, latest.clone());
    }
    let update_available = is_newer(&latest, CURRENT_VERSION);
    Ok(LiveVersionCheck {
        current: CURRENT_VERSION.to_string(),
        latest,
        update_available,
        install_method: InstallMethod::detect(),
    })
}

fn print_stderr_notice(latest: &str, method: InstallMethod) {
    eprintln!(
        "\nTermBridge 更新可用：当前 v{CURRENT_VERSION} → v{latest}\n\
         升级方式：{cmd}\n\
         升级后运行 `termbridge skill install` 可一键同步 SKILL.md\n\
         禁用检查：{UPDATE_CHECK_ENV}=1\n",
        cmd = method.upgrade_command(),
    );
}

// ───────────────────────────────────────────────────────────────────────────
// 实现细节（均可单测，不触网）
// ───────────────────────────────────────────────────────────────────────────

/// 解析 `vX.Y.Z` / `X.Y.Z` 为数值三元组；解析失败返回 None
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.strip_prefix('v').unwrap_or(s);
    let mut it = s.split('.');
    let (major, minor, patch) = (it.next()?, it.next()?, it.next()?);
    Some((major.parse().ok()?, minor.parse().ok()?, patch.parse().ok()?))
}

/// `a` 是否严格新于 `b`（数值比较，非字典序）；任一解析失败视为不新
fn is_newer(a: &str, b: &str) -> bool {
    match (parse_version(a), parse_version(b)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn cache_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("termbridge").join(CACHE_FILE))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache(path: &Path) -> Option<UpdateCache> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache(path: &Path, version: String) {
    write_cache_at(path, version, now_unix());
}

fn write_cache_at(path: &Path, version: String, checked_at_unix: u64) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let cache = UpdateCache { version, checked_at_unix };
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    // 原子写入：唯一临时文件 + rename，避免并发启动时产生半截 JSON
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_name = format!(
        ".{CACHE_FILE}.tmp-{}-{seq}",
        std::process::id(),
    );
    let tmp_path = path.with_file_name(tmp_name);
    if fs::write(&tmp_path, &bytes).is_ok() {
        if fs::rename(&tmp_path, path).is_err() {
            // Windows 目标文件可能正被并发读锁住，退回直接覆盖并清理临时文件
            let _ = fs::remove_file(&tmp_path);
            let _ = fs::write(path, &bytes);
        }
    }
}

/// 查询 GitHub Releases 最新版 tag（返回去掉前导 v 的版本号）
fn fetch_latest_version_with_timeout(timeout: Duration) -> anyhow::Result<String> {
    let url =
        format!("https://api.github.com/repos/{REPO_OWNER}/{REPO_NAME}/releases/latest");
    let agent = ureq::AgentBuilder::new()
        .try_proxy_from_env(true)
        .timeout(timeout)
        .build();
    let response = agent
        .get(&url)
        .set("User-Agent", "termbridge-update-check")
        .set("Accept", "application/vnd.github+json")
        .call()?;
    let body: serde_json::Value = serde_json::from_str(&response.into_string()?)?;
    let tag = body
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("release payload missing tag_name"))?;
    Ok(tag.trim_start_matches('v').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 每个测试独立目录（测试名后缀）：两个测试曾共享同一 pid 命名路径，
    /// 并发执行时 roundtrip 写入的缓存可能被 cache_missing_is_stale 读到
    /// （v0.3.2 macOS CI 实测 flaky）。
    fn temp_dir(test: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "termbridge-update-check-test-{test}-{}",
            std::process::id()
        ))
    }

    #[test]
    fn parse_version_handles_v_prefix_and_numbers() {
        assert_eq!(parse_version("0.2.1"), Some((0, 2, 1)));
        assert_eq!(parse_version("v1.10.3"), Some((1, 10, 3)));
        assert_eq!(parse_version("abc"), None);
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.x"), None);
    }

    #[test]
    fn is_newer_uses_numeric_not_lexicographic() {
        assert!(is_newer("0.3.0", "0.2.21"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("0.2.1", "0.2.1"));
        assert!(!is_newer("0.2.1", "0.3.0"));
        assert!(!is_newer("garbage", "0.2.1"));
    }

    #[test]
    fn cache_roundtrip_and_throttle() {
        let dir = temp_dir("roundtrip");
        let path = dir.join(CACHE_FILE);
        let _ = fs::remove_file(&path);

        // fresh: checked_at = now → not stale（24h 内）
        write_cache(&path, "0.3.0".to_string());
        let cache = read_cache(&path).expect("cache should exist");
        assert_eq!(cache.version, "0.3.0");
        assert!(!is_stale(cache.checked_at_unix, now_unix()));

        // stale: 25h 前检查 → stale
        let cache = UpdateCache { version: "0.3.0".into(), checked_at_unix: now_unix() - 25 * 3600 };
        fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
        assert!(is_stale(
            read_cache(&path).unwrap().checked_at_unix,
            now_unix(),
        ));

        let _ = fs::remove_file(&path);
    }

    fn is_stale(checked_at_unix: u64, now: u64) -> bool {
        now.saturating_sub(checked_at_unix) >= THROTTLE_SECS
    }

    #[test]
    fn cache_missing_is_stale() {
        let dir = temp_dir("missing");
        let path = dir.join(CACHE_FILE);
        let _ = fs::remove_file(&path);
        assert!(read_cache(&path).is_none());
    }

    #[test]
    fn detect_install_method_from_exe_path() {
        assert_eq!(
            InstallMethod::detect_from("/home/u/.npm/_npx/1234/node_modules/@summerxzp/termbridge-linux-x64/termbridge", true),
            InstallMethod::Npx
        );
        assert_eq!(
            InstallMethod::detect_from("/usr/local/lib/node_modules/@summerxzp/termbridge-linux-x64/termbridge", false),
            InstallMethod::NpmGlobal
        );
        assert_eq!(
            InstallMethod::detect_from("/home/u/code/TermBridge/target/release/termbridge-mcp", false),
            InstallMethod::SourceBuild
        );
        assert_eq!(
            InstallMethod::detect_from("/home/u/.local/lib/termbridge/termbridge", false),
            InstallMethod::Standalone
        );
    }

    #[test]
    fn cached_update_notice_formats_only_when_newer() {
        let dir = temp_dir("notice");
        let path = dir.join(CACHE_FILE);
        write_cache(&path, "0.4.0".to_string());
        let notice = cached_update_notice_from(&path, "0.3.5", InstallMethod::NpmGlobal)
            .expect("newer version should produce notice");
        assert!(notice.contains("v0.3.5 -> v0.4.0"));
        assert!(notice.contains("npm install -g @summerxzp/termbridge-mcp@latest"));

        assert!(cached_update_notice_from(&path, "0.4.0", InstallMethod::NpmGlobal).is_none());
        let _ = fs::remove_file(&path);
    }
}