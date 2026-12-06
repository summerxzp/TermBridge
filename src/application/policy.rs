//! PolicyManager + DefaultPolicy —— Application 层危险动作拦截（PLAN.md §8 / Phase 2）
//!
//! 设计：
//! - `DefaultPolicy`：硬编码 blocklist（Deny）+ confirm 列表（Confirm）+ 默认 Allow
//! - `PolicyManager`：管理多个 Policy 链，按顺序调用，任一 Deny 则 Deny
//!
//! 关键约束（PLAN.md §8）：
//! - Policy 在 Application 层拦截，不侵入 SSH / infrastructure 层
//! - blocklist 是 best-effort（命令可变形成绕过），日志 WARN 提示非绝对安全
//! - Phase 2 的 Confirm 等同 Deny（无 HITL UI），但错误码区分供 Agent 处理
//!
//! 正则编译：用 `std::sync::OnceLock` 进程级编译一次复用（借鉴 infrastructure/redact.rs）。

use std::sync::OnceLock;

use regex::Regex;

use crate::application::path_policy::normalize_remote_path_lexical;
use crate::domain::policy::{Action, ApprovalMode, Decision, Policy};

// ───────────────────────────────────────────────────────────────────────────
// blocklist / confirm 正则（进程级编译一次）
// ───────────────────────────────────────────────────────────────────────────

/// blocklist 正则：命中即 Deny（PLAN.md §8，Phase 2 硬编码）。
///
/// 顺序：先 blocklist（Deny），后 confirm（Confirm）。
/// 任一行命中 blocklist → 整条 Deny。
static BLOCKLIST_RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();

/// confirm 列表正则：命中即 Confirm（PLAN.md §8，Phase 2 硬编码）。
static CONFIRM_RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();

/// 获取 blocklist 正则列表（懒编译）。
fn blocklist() -> &'static [(&'static str, Regex)] {
    BLOCKLIST_RES.get_or_init(|| {
        vec![
            // rm -rf / —— 递归删根（覆盖 -rf / -fr / -r -f / --recursive --force / --no-preserve-root / /*）
            (
                "rm -rf / (递归删根)",
                Regex::new(r"\brm\s+(?:-[a-zA-Z0-9-]+(?:\s+|$))+/(?:\*|\s|;|&&|\|\||\||$)")
                    .expect("blocklist 正则 rm-rf-root 编译失败"),
            ),
            // mkfs —— 格式化文件系统（命令位置）
            (
                "mkfs (格式化)",
                Regex::new(r"(?:^|[;&|(]\s*|\bsudo\s+(?:-\S+\s+)*)(?:/(?:usr/)?s?bin/)?mkfs(?:\.\w+)?\b")
                    .expect("blocklist 正则 mkfs 编译失败"),
            ),
            // dd if=...of=/dev/... —— 写块设备（排除 /dev/null、/dev/stdout、/dev/stderr 等安全伪设备）
            (
                "dd of=/dev/ (写设备)",
                Regex::new(r"\bdd\b[^\n]*\bof=/dev/(?:sd|nvme|hd|vd|xvd|mmcblk|loop|md|dm-|mapper/|disk|ram|nbd|sr)")
                    .expect("blocklist 正则 dd-of-dev 编译失败"),
            ),
            // fork bomb :(){:|:&};: —— 检测函数定义特征 :(){
            (
                "fork bomb :(){",
                Regex::new(r":\s*\(\s*\)\s*\{")
                    .expect("blocklist 正则 fork-bomb 编译失败"),
            ),
            // shutdown / reboot / halt / poweroff / init 0 —— 锚定在命令位置（避免误杀 `last reboot` / `grep reboot`）
            (
                "shutdown/reboot/halt/poweroff (关机重启)",
                Regex::new(r"(?:^|[;&|(]\s*|\bsudo\s+(?:-\S+\s+)*)(?:/(?:usr/)?s?bin/)?(?:shutdown|reboot|halt|poweroff|init\s+0)\b")
                    .expect("blocklist 正则 shutdown 编译失败"),
            ),
            // chmod -R 777 / —— 全局权限放开（覆盖 0777 / 777 / -R 顺序互换 / /*）
            (
                "chmod -R 777 / (全局权限)",
                Regex::new(r"\bchmod\s+(?:(?:-R|--recursive)\s+0?777|0?777\s+(?:-R|--recursive))\s+/(?:\*|\s|;|$)")
                    .expect("blocklist 正则 chmod-777 编译失败"),
            ),
            // > /dev/sdX / /dev/nvme... —— 重定向写块设备
            (
                "> /dev/ (重定向写设备)",
                Regex::new(r">\s*/dev/(sd|nvme|hd|vd|xvd|disk|mmcblk)")
                    .expect("blocklist 正则 redirect-dev 编译失败"),
            ),
            // :(){:|:&};: fork bomb 完整形式 —— 也检测 :|:& 核心片段
            (
                "fork bomb :|:&",
                Regex::new(r":\s*\|\s*:\s*&")
                    .expect("blocklist 正则 fork-bomb-core 编译失败"),
            ),
        ]
    })
}

/// 获取 confirm 正则列表（懒编译）。
fn confirm_list() -> &'static [(&'static str, Regex)] {
    CONFIRM_RES.get_or_init(|| {
        vec![
            // rm -rf <非根> —— 递归删除（含 -r -f 分离写法 / --recursive）
            (
                "rm -rf (递归删除)",
                Regex::new(r"\brm\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)(?:\s+-\S+)*\s+\S")
                    .expect("confirm 正则 rm-rf 编译失败"),
            ),
            (
                "rm -fr (递归删除)",
                Regex::new(r"\brm\s+-[a-zA-Z]*f[a-zA-Z]*[rR][a-zA-Z]*\s+\S")
                    .expect("confirm 正则 rm-fr 编译失败"),
            ),
            (
                "rm -f -r (递归删除)",
                Regex::new(r"\brm\s+(?:-[a-zA-Z]*f[a-zA-Z]*|--force)\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)\s+\S")
                    .expect("confirm 正则 rm-f-r 编译失败"),
            ),
            // sudo —— 提权
            (
                "sudo (提权)",
                Regex::new(r"\bsudo\b")
                    .expect("confirm 正则 sudo 编译失败"),
            ),
            // kill -9 —— 强杀进程
            (
                "kill -9 (强杀)",
                Regex::new(r"\bkill\s+-9\b")
                    .expect("confirm 正则 kill-9 编译失败"),
            ),
            // kill -KILL —— 强杀进程（信号名形式）
            (
                "kill -KILL (强杀)",
                Regex::new(r"\bkill\s+-KILL\b")
                    .expect("confirm 正则 kill-KILL 编译失败"),
            ),
            // iptables —— 防火墙修改
            (
                "iptables (防火墙修改)",
                Regex::new(r"\biptables\b")
                    .expect("confirm 正则 iptables 编译失败"),
            ),
            // crontab -r —— 删除 cron 任务
            (
                "crontab -r (删 cron)",
                Regex::new(r"\bcrontab\s+-r\b")
                    .expect("confirm 正则 crontab-r 编译失败"),
            ),
        ]
    })
}

// ───────────────────────────────────────────────────────────────────────────
// DefaultPolicy
// ───────────────────────────────────────────────────────────────────────────

/// 默认策略（PLAN.md §8，Phase 2）。
///
/// 规则：
/// - `Action::SendInput`：多行输入按行扫描，任一行命中 blocklist → Deny；
///   否则任一行命中 confirm → Confirm；都不命中 → Allow。
/// - `Action::SftpTransfer`：upload 到 /dev/、/etc/ 等敏感路径 → Confirm；
///   download 一般 Allow（路径策略由 PathPolicy 单独管）。
/// - `Action::SftpRemove`：recursive 删除 → Deny；非递归 → Confirm。
/// - `Action::SftpChmod`：777 → Confirm；其他 Allow。
///
/// blocklist 是 best-effort：命令可变形成绕过（如 base64 编码、变量拼接），
/// 日志 WARN 提示非绝对安全。真正的安全应靠最小权限原则 + 审计。
pub struct DefaultPolicy;

impl DefaultPolicy {
    /// 创建默认策略实例。
    pub fn new() -> Self {
        // 启动时 WARN 提示：blocklist 是 best-effort，非绝对安全
        tracing::warn!(
            "DefaultPolicy: blocklist 为 best-effort（命令可变形成绕过），\
             非绝对安全；生产环境应配合最小权限 + 审计"
        );
        Self
    }

    /// 保守判断：整行是否为"单个 sudo -n 调用且无 shell 复合构造"（ADR-0018）。
    ///
    /// 安全原则：sudo -n 只消除密码交互风险，不降低命令权限/影响。
    /// 本函数只决定"是否豁免 sudo confirm"，blocklist 和其他 confirm 规则
    /// （如 rm -rf）仍由 check_line 主流程独立生效。
    ///
    /// 放行条件（全部满足）：
    /// 1. 行内 sudo 仅出现一次
    /// 2. sudo 是行首命令（允许前导空白）
    /// 3. sudo 后紧跟 -n 或 --non-interactive
    /// 4. 行内无 shell 链接/复合构造：; && || | $( ` <( >(
    fn sudo_non_interactive_passthrough(line: &str) -> bool {
        let trimmed = line.trim();

        // 条件 4：无 shell 复合构造（含后台运行 `&`，先查快速短路）
        let chain_markers = [";", "&&", "||", "|", "&", "$(", "`", "<(", ">("];
        if chain_markers.iter().any(|m| trimmed.contains(m)) {
            return false;
        }

        // 条件 1+2+3：token 级检查 + 词边界计数（防 `sudo -n sh -c "sudo ..."` 绕过，C6）
        let mut tokens = trimmed.split_whitespace();
        if tokens.next() != Some("sudo") {
            return false;
        }
        match tokens.next() {
            Some(t) if t == "-n" || t == "--non-interactive" => {}
            _ => return false,
        }
        static SUDO_WORD_RE: OnceLock<Regex> = OnceLock::new();
        let sudo_re = SUDO_WORD_RE.get_or_init(|| Regex::new(r"\bsudo\b").expect("sudo re"));
        if sudo_re.find_iter(trimmed).count() != 1 {
            return false;
        }
        true
    }

    /// 对单行命令文本做 blocklist + confirm 检查。
    ///
    /// 返回：Deny / Confirm / None（未命中任何规则）。
    fn check_line(line: &str) -> Option<Decision> {
        // 1. blocklist 优先：任一命中 → Deny
        //    注意：rm 根规则需额外确认确实带有递归标志（-r/-R/--recursive），避免误杀 `rm -f /foo`
        for (desc, re) in blocklist() {
            if re.is_match(line) {
                if desc.starts_with("rm -rf /") && !has_rm_recursive_flag(line) {
                    continue;
                }
                tracing::warn!(
                    rule = %desc,
                    line = %line,
                    "DefaultPolicy: 命中 blocklist, Deny"
                );
                return Some(Decision::Deny);
            }
        }
        // 2. confirm：逐条检查，sudo 规则在 sudo_non_interactive_passthrough 命中时跳过
        for (desc, re) in confirm_list() {
            // sudo 智能放行：仅豁免 sudo confirm，不豁免其他 confirm
            if desc.starts_with("sudo") && Self::sudo_non_interactive_passthrough(line) {
                tracing::info!(
                    line = %line,
                    "DefaultPolicy: sudo -n 非交互, 豁免 sudo confirm"
                );
                continue;
            }
            if re.is_match(line) {
                tracing::info!(
                    rule = %desc,
                    line = %line,
                    "DefaultPolicy: 命中 confirm 列表, Confirm"
                );
                return Some(Decision::Confirm);
            }
        }
        None
    }

    /// 对多行输入按行扫描。
    ///
    /// 任一行命中 blocklist → Deny；否则任一行命中 confirm → Confirm；都不命中 → Allow。
    ///
    /// 优先级与 PolicyManager 一致：Deny 立即短路返回，Confirm 不短路（继续扫描后续行，
    /// 以防后面有 blocklist 命中）。
    fn check_send_input(data: &str) -> Decision {
        // 归一化输入（C6）：
        // 1. 模拟 PTY 退格（\x08 / \x7f），堵住 `rX\x7fm -rf /` 绕过；
        // 2. 折叠 shell 行续接 `\\\r?\n`，堵住 `rm \\\n-rf /` 绕过；
        // 3. 同时按 `\n` 与独立 `\r`（PTY Enter）分行。
        let normalized = normalize_pty_command_input(data);
        let mut result = Decision::Allow;
        for line in normalized.split(['\n', '\r']) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(d) = Self::check_line(trimmed) {
                match d {
                    Decision::Deny => return Decision::Deny,
                    Decision::Confirm => result = Decision::Confirm,
                    Decision::Allow => {}
                }
            }
        }
        result
    }

    /// 对 SFTP 传输动作检查。
    fn check_sftp_transfer(direction: &crate::domain::provider::TransferDirection, remote: &str) -> Decision {
        use crate::domain::provider::TransferDirection;
        // upload 到敏感路径（/dev、/etc、/boot、/sys、/proc 及其子路径）→ Confirm
        // 同时匹配目录本身（如 `/etc`）与子路径（`/etc/...`），堵住 upload_dir 到 `/etc` 绕过（C6）
        if matches!(direction, TransferDirection::Upload) {
            let sensitive = ["/dev", "/etc", "/boot", "/sys", "/proc"];
            let normalized = normalize_remote_path_lexical(remote);
            let trimmed = normalized.trim_end_matches('/');
            if sensitive
                .iter()
                .any(|p| trimmed == *p || trimmed.starts_with(&format!("{p}/")))
            {
                return Decision::Confirm;
            }
        }
        Decision::Allow
    }

    /// 对 SFTP 删除动作检查。
    fn check_sftp_remove(remote: &str, recursive: bool) -> Decision {
        // 递归删除根或 /etc / /usr 等系统目录 → Deny
        // P2-1：critical 匹配同样基于词法规范化路径——`//etc` 不规范化时
        // 不命中 Deny，会被降级为 Confirm（Deny 优先级被绕过）。
        if recursive {
            let critical = ["/", "/etc", "/usr", "/var", "/boot", "/sys", "/proc", "/lib", "/bin", "/sbin"];
            let normalized = normalize_remote_path_lexical(remote);
            if critical.iter().any(|p| normalized == *p || normalized.starts_with(&format!("{p}/"))) {
                return Decision::Deny;
            }
            // 其他递归删除 → Confirm
            return Decision::Confirm;
        }
        // 非递归删除 → Confirm（删除本身有风险）
        Decision::Confirm
    }

    /// 对 SFTP chmod 动作检查。
    fn check_sftp_chmod(remote: &str, mode: &str) -> Decision {
        // 敏感系统目录上授予 world-writable（other+w, 0o002）或 setuid/setgid（0o6000）→ Confirm
        let parsed = u32::from_str_radix(mode.trim().trim_start_matches("0o"), 8).ok();
        let risky_mode = mode == "777"
            || mode.contains("777")
            || parsed.is_some_and(|m| (m & 0o002) != 0 || (m & 0o6000) != 0);
        if risky_mode {
            let sensitive = ["/etc", "/var", "/usr", "/boot", "/sys", "/bin", "/sbin", "/lib"];
            let normalized = normalize_remote_path_lexical(remote);
            let trimmed = normalized.trim_end_matches('/');
            if sensitive
                .iter()
                .any(|p| trimmed == *p || trimmed.starts_with(&format!("{p}/")))
            {
                return Decision::Confirm;
            }
        }
        Decision::Allow
    }
}

/// 检查命令行中的 `rm` 是否携带递归选项（`-r`/`-R`/`-rf`/`--recursive`）。
fn has_rm_recursive_flag(line: &str) -> bool {
    let mut after_rm = false;
    for tok in line.split_whitespace() {
        if tok == "rm" || tok.ends_with("/rm") {
            after_rm = true;
            continue;
        }
        if !after_rm {
            continue;
        }
        if tok == "--" {
            break;
        }
        if tok == "--recursive" {
            return true;
        }
        if let Some(short) = tok.strip_prefix('-') {
            if !short.starts_with('-') && (short.contains('r') || short.contains('R')) {
                return true;
            }
        }
    }
    false
}

/// 归一化 PTY 命令输入：应用退格字符 + 折叠反斜杠行续接。
fn normalize_pty_command_input(data: &str) -> String {
    let mut erased = String::with_capacity(data.len());
    for ch in data.chars() {
        if ch == '\x08' || ch == '\x7f' {
            if !matches!(erased.chars().last(), Some('\n' | '\r') | None) {
                erased.pop();
            }
        } else {
            erased.push(ch);
        }
    }
    erased.replace("\\\r\n", "").replace("\\\n", "")
}

impl Default for DefaultPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy for DefaultPolicy {
    fn authorize(&self, action: &Action) -> Decision {
        match action {
            Action::SendInput { data, .. } => Self::check_send_input(data),
            Action::SftpTransfer { direction, remote, .. } => {
                Self::check_sftp_transfer(direction, remote)
            }
            Action::SftpRemove { remote, recursive } => {
                Self::check_sftp_remove(remote, *recursive)
            }
            Action::SftpChmod { remote, mode } => Self::check_sftp_chmod(remote, mode),
        }
    }

    fn name(&self) -> &'static str {
        "DefaultPolicy"
    }
}

// ───────────────────────────────────────────────────────────────────────────
// PolicyManager —— 管理多个 Policy 链
// ───────────────────────────────────────────────────────────────────────────

/// Policy 链管理器（PLAN.md §8）。
///
/// 按顺序调用各 Policy，合并判决：
/// - 任一 Deny → Deny（最严格优先）
/// - 任一 Confirm（无 Deny）→ Confirm
/// - 全 Allow → Allow
///
/// DefaultPolicy 作为默认链中的第一个。未来可加 RulePolicy 等。
pub struct PolicyManager {
    policies: Vec<Box<dyn Policy>>,
}

impl PolicyManager {
    /// 创建空链的 PolicyManager（调用方自行 add Policy）。
    pub fn new() -> Self {
        Self { policies: Vec::new() }
    }

    /// 创建默认链：[DefaultPolicy]。
    pub fn with_default() -> Self {
        let mut mgr = Self::new();
        mgr.add(Box::new(DefaultPolicy::new()));
        mgr
    }

    /// 追加一个 Policy 到链尾。
    pub fn add(&mut self, policy: Box<dyn Policy>) {
        self.policies.push(policy);
    }

    /// 链中 Policy 数量。
    pub fn len(&self) -> usize {
        self.policies.len()
    }

    /// 链是否为空。
    pub fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }

    /// 按顺序调用各 Policy，合并判决。
    ///
    /// 合并规则（PLAN.md §8）：
    /// - 任一 Deny → Deny
    /// - 任一 Confirm（无 Deny）→ Confirm
    /// - 全 Allow → Allow
    pub fn authorize(&self, action: &Action) -> Decision {
        let mut result = Decision::Allow;
        for p in &self.policies {
            let d = p.authorize(action);
            match d {
                Decision::Deny => {
                    // 任一 Deny 立即返回 Deny（最严格优先）
                    tracing::info!(
                        policy = %p.name(),
                        "PolicyManager: policy 返回 Deny，链式判决 Deny"
                    );
                    return Decision::Deny;
                }
                Decision::Confirm => {
                    // Confirm 记录，继续检查后续 Policy 是否 Deny
                    tracing::info!(
                        policy = %p.name(),
                        "PolicyManager: policy 返回 Confirm，继续检查后续"
                    );
                    result = Decision::Confirm;
                }
                Decision::Allow => {}
            }
        }
        result
    }

    /// 带 approval_mode 的链式判决（ADR-0018）。
    ///
    /// 评估顺序（defense-in-depth 定位）：
    /// 1. 先跑完整 policy 链 → 若任一返回 `Deny` → 返回 `Deny`
    ///    （hard safety boundary，unrestricted 也不绕过）
    /// 2. 若 unrestricted → 返回 `Allow`（跳过 confirm 类 guardrail）
    /// 3. 若 standard → 返回链式结果（Confirm / Allow）
    ///
    /// 即：`unrestricted` 只解除 TermBridge 的 confirm 类 guardrail，
    /// 不绕过 hard-deny rules / SSH 安全检查 / credential 隔离 / protocol invariants。
    pub fn authorize_with_approval(&self, action: &Action, approval: ApprovalMode) -> Decision {
        let decision = self.authorize(action);
        match decision {
            // hard deny 永远生效，unrestricted 也不绕过
            Decision::Deny => Decision::Deny,
            // unrestricted 跳过 confirm → Allow
            Decision::Confirm if approval == ApprovalMode::Unrestricted => {
                tracing::warn!(
                    "PolicyManager: session approval_mode=Unrestricted, 跳过 confirm guardrail"
                );
                Decision::Allow
            }
            // standard 或 Allow → 原样返回
            other => other,
        }
    }
}

impl Default for PolicyManager {
    fn default() -> Self {
        Self::with_default()
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 测试
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::provider::TransferDirection;

    // ── DefaultPolicy blocklist 测试 ──────────────────────────────────

    #[test]
    fn blocklist_rm_rf_root_denied() {
        let p = DefaultPolicy::new();
        for cmd in [
            "rm -rf /",
            "rm -rf / ",
            "rm -rf /home && rm -rf /",
            "rm -rvf /",
            "rm -fr /",
            "rm -rfv /",
        ] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    #[test]
    fn blocklist_mkfs_denied() {
        let p = DefaultPolicy::new();
        for cmd in ["mkfs.ext4 /dev/sda1", "mkfs /dev/sda1", "mkfs.xfs /dev/nvme0n1"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    #[test]
    fn blocklist_dd_to_device_denied() {
        let p = DefaultPolicy::new();
        for cmd in [
            "dd if=/dev/zero of=/dev/sda bs=1M",
            "dd if=image.iso of=/dev/sdb",
        ] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    #[test]
    fn blocklist_fork_bomb_denied() {
        let p = DefaultPolicy::new();
        for cmd in [":(){ :|:& };:", ":(){:|:&};:", ": () { : | : & } ; :"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    #[test]
    fn blocklist_shutdown_reboot_denied() {
        let p = DefaultPolicy::new();
        for cmd in ["shutdown -h now", "reboot", "halt", "poweroff", "init 0"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    #[test]
    fn blocklist_chmod_777_root_denied() {
        let p = DefaultPolicy::new();
        for cmd in ["chmod -R 777 /", "chmod -R 777 / "] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    #[test]
    fn blocklist_redirect_to_device_denied() {
        let p = DefaultPolicy::new();
        for cmd in [
            "echo foo > /dev/sda",
            "cat /dev/zero > /dev/sdb",
            "dd if=/dev/zero > /dev/nvme0n1",
        ] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Deny, "应 Deny: {cmd}");
        }
    }

    // ── DefaultPolicy confirm 测试 ───────────────────────────────────

    #[test]
    fn confirm_sudo_returns_confirm() {
        let p = DefaultPolicy::new();
        for cmd in ["sudo ls", "sudo apt update", "sudo -i"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Confirm, "应 Confirm: {cmd}");
        }
    }

    #[test]
    fn confirm_rm_rf_non_root_returns_confirm() {
        let p = DefaultPolicy::new();
        // rm -rf /tmp/foo 命中 confirm 但不命中 blocklist（/ 后跟 tmp 不是空白/行尾）
        for cmd in ["rm -rf /tmp/foo", "rm -rf ./build", "rm -fr ~/old"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Confirm, "应 Confirm: {cmd}");
        }
    }

    #[test]
    fn confirm_kill_9_returns_confirm() {
        let p = DefaultPolicy::new();
        for cmd in ["kill -9 1234", "kill -KILL 5678"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Confirm, "应 Confirm: {cmd}");
        }
    }

    #[test]
    fn confirm_iptables_returns_confirm() {
        let p = DefaultPolicy::new();
        for cmd in ["iptables -F", "iptables -A INPUT -p tcp --dport 22 -j ACCEPT"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Confirm, "应 Confirm: {cmd}");
        }
    }

    #[test]
    fn confirm_crontab_r_returns_confirm() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::send_input("s1", "crontab -r"));
        assert_eq!(d, Decision::Confirm);
    }

    // ── DefaultPolicy allow 测试 ─────────────────────────────────────

    #[test]
    fn allow_normal_commands() {
        let p = DefaultPolicy::new();
        for cmd in [
            "ls -la",
            "pwd",
            "echo hello",
            "cat /etc/hostname",
            "grep foo bar.txt",
            "python -m http.server",
            "git status",
            "cd /tmp && ls",
            "ps aux",
            "df -h",
        ] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Allow, "应 Allow: {cmd}");
        }
    }

    #[test]
    fn allow_empty_input() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::send_input("s1", ""));
        assert_eq!(d, Decision::Allow);
    }

    // ── 多行输入扫描测试 ─────────────────────────────────────────────

    #[test]
    fn multiline_blocklist_any_line_denies_all() {
        let p = DefaultPolicy::new();
        // 第一行普通命令，第二行危险命令 → 整条 Deny
        let input = "ls -la\nrm -rf /\necho done";
        let d = p.authorize(&Action::send_input("s1", input));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn multiline_confirm_any_line_confirms() {
        let p = DefaultPolicy::new();
        let input = "ls -la\nsudo apt update\necho done";
        let d = p.authorize(&Action::send_input("s1", input));
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn multiline_all_allow_returns_allow() {
        let p = DefaultPolicy::new();
        let input = "ls -la\npwd\necho hello";
        let d = p.authorize(&Action::send_input("s1", input));
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn multiline_blocklist_takes_priority_over_confirm() {
        let p = DefaultPolicy::new();
        // sudo (confirm) + rm -rf / (deny) → Deny（blocklist 优先）
        let input = "sudo ls\nrm -rf /";
        let d = p.authorize(&Action::send_input("s1", input));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn multiline_with_crlf_line_endings() {
        let p = DefaultPolicy::new();
        let input = "ls -la\r\nrm -rf /\r\n";
        let d = p.authorize(&Action::send_input("s1", input));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn multiline_skips_empty_lines() {
        let p = DefaultPolicy::new();
        let input = "\n\n  \nls -la\n";
        let d = p.authorize(&Action::send_input("s1", input));
        assert_eq!(d, Decision::Allow);
    }

    // ── SFTP 动作测试 ────────────────────────────────────────────────

    #[test]
    fn sftp_transfer_upload_to_dev_confirms() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpTransfer {
            direction: TransferDirection::Upload,
            local: "/tmp/file".into(),
            remote: "/dev/sda".into(),
        });
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn sftp_transfer_upload_to_etc_confirms() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpTransfer {
            direction: TransferDirection::Upload,
            local: "/tmp/file".into(),
            remote: "/etc/passwd".into(),
        });
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn sftp_transfer_normal_allows() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpTransfer {
            direction: TransferDirection::Upload,
            local: "/tmp/file".into(),
            remote: "/home/user/file".into(),
        });
        assert_eq!(d, Decision::Allow);

        let d = p.authorize(&Action::SftpTransfer {
            direction: TransferDirection::Download,
            local: "/tmp/file".into(),
            remote: "/etc/passwd".into(),
        });
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn sftp_remove_recursive_root_denied() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpRemove {
            remote: "/".into(),
            recursive: true,
        });
        assert_eq!(d, Decision::Deny);

        let d = p.authorize(&Action::SftpRemove {
            remote: "/etc".into(),
            recursive: true,
        });
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn sftp_remove_recursive_non_critical_confirms() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpRemove {
            remote: "/tmp/foo".into(),
            recursive: true,
        });
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn sftp_remove_non_recursive_confirms() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpRemove {
            remote: "/tmp/file.txt".into(),
            recursive: false,
        });
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn sftp_chmod_777_system_dir_confirms() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpChmod {
            remote: "/etc/passwd".into(),
            mode: "777".into(),
        });
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn sftp_chmod_normal_allows() {
        let p = DefaultPolicy::new();
        let d = p.authorize(&Action::SftpChmod {
            remote: "/tmp/file".into(),
            mode: "755".into(),
        });
        assert_eq!(d, Decision::Allow);
    }

    // ── P2-1：raw 路径绕过敏感表（词法规范化修复）────────────────────

    /// upload 到敏感路径的 raw 变体必须与规范形态同判：
    /// `//etc/passwd` / `/tmp/../etc/x` / `~/../etc/x` 在 realpath 前就能被
    /// 词法规范化还原为 `/etc/...`，不得绕过 Confirm。
    #[test]
    fn sftp_transfer_upload_bypass_strings_hit_confirm() {
        let p = DefaultPolicy::new();
        for remote in ["//etc/passwd", "/tmp/../etc/x", "~/../etc/x", "//dev//sda"] {
            let d = p.authorize(&Action::SftpTransfer {
                direction: TransferDirection::Upload,
                local: "/tmp/file".into(),
                remote: remote.into(),
            });
            assert_eq!(d, Decision::Confirm, "应 Confirm: {remote}");
        }
    }

    /// 词法规范化不得误伤：用户家目录下自己的 etc / tmp 目录仍 Allow。
    #[test]
    fn sftp_transfer_upload_tilde_paths_still_allow() {
        let p = DefaultPolicy::new();
        for remote in ["~/etc/x", "~/tmp/x"] {
            let d = p.authorize(&Action::SftpTransfer {
                direction: TransferDirection::Upload,
                local: "/tmp/file".into(),
                remote: remote.into(),
            });
            assert_eq!(d, Decision::Allow, "应 Allow（家目录不误伤）: {remote}");
        }
    }

    /// 递归删除的 raw 变体不得把 Deny 降级为 Confirm（Deny 优先级保持）。
    #[test]
    fn sftp_remove_recursive_bypass_strings_hit_deny() {
        let p = DefaultPolicy::new();
        for remote in ["//etc", "/tmp/../etc", "//", "/../"] {
            let d = p.authorize(&Action::SftpRemove {
                remote: remote.into(),
                recursive: true,
            });
            assert_eq!(d, Decision::Deny, "应 Deny: {remote}");
        }
    }

    /// chmod 777 的 raw 变体与规范形态同判。
    #[test]
    fn sftp_chmod_bypass_strings_hit_confirm() {
        let p = DefaultPolicy::new();
        for remote in ["//etc/passwd", "/tmp/../etc/x", "~/../etc/passwd"] {
            let d = p.authorize(&Action::SftpChmod {
                remote: remote.into(),
                mode: "777".into(),
            });
            assert_eq!(d, Decision::Confirm, "应 Confirm: {remote}");
        }
    }

    // ── PolicyManager 链式判决测试 ───────────────────────────────────

    /// 测试用 Policy：始终返回指定 Decision。
    struct StubPolicy {
        decision: Decision,
        name_str: &'static str,
    }

    impl Policy for StubPolicy {
        fn authorize(&self, _action: &Action) -> Decision {
            self.decision
        }
        fn name(&self) -> &'static str {
            self.name_str
        }
    }

    #[test]
    fn policy_manager_default_chain_has_default_policy() {
        let mgr = PolicyManager::with_default();
        assert_eq!(mgr.len(), 1);
        assert!(!mgr.is_empty());
    }

    #[test]
    fn policy_manager_all_allow_returns_allow() {
        let mut mgr = PolicyManager::new();
        mgr.add(Box::new(StubPolicy { decision: Decision::Allow, name_str: "Stub1" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Allow, name_str: "Stub2" }));
        let d = mgr.authorize(&Action::send_input("s1", "ls"));
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn policy_manager_any_deny_returns_deny() {
        let mut mgr = PolicyManager::new();
        mgr.add(Box::new(StubPolicy { decision: Decision::Allow, name_str: "Stub1" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Deny, name_str: "Stub2" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Confirm, name_str: "Stub3" }));
        let d = mgr.authorize(&Action::send_input("s1", "ls"));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn policy_manager_confirm_without_deny_returns_confirm() {
        let mut mgr = PolicyManager::new();
        mgr.add(Box::new(StubPolicy { decision: Decision::Allow, name_str: "Stub1" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Confirm, name_str: "Stub2" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Allow, name_str: "Stub3" }));
        let d = mgr.authorize(&Action::send_input("s1", "ls"));
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn policy_manager_deny_takes_priority_over_confirm() {
        let mut mgr = PolicyManager::new();
        mgr.add(Box::new(StubPolicy { decision: Decision::Confirm, name_str: "Stub1" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Deny, name_str: "Stub2" }));
        let d = mgr.authorize(&Action::send_input("s1", "ls"));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn policy_manager_deny_short_circuits() {
        // Deny 应立即返回，不调用后续 Policy
        let mut mgr = PolicyManager::new();
        mgr.add(Box::new(StubPolicy { decision: Decision::Deny, name_str: "Stub1" }));
        mgr.add(Box::new(StubPolicy { decision: Decision::Allow, name_str: "Stub2" }));
        let d = mgr.authorize(&Action::send_input("s1", "ls"));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn policy_manager_empty_chain_returns_allow() {
        let mgr = PolicyManager::new();
        let d = mgr.authorize(&Action::send_input("s1", "rm -rf /"));
        assert_eq!(d, Decision::Allow, "空链应 Allow（无 Policy 拦截）");
    }

    #[test]
    fn policy_manager_default_chain_denies_dangerous() {
        let mgr = PolicyManager::with_default();
        let d = mgr.authorize(&Action::send_input("s1", "rm -rf /"));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn policy_manager_default_chain_confirms_sudo() {
        let mgr = PolicyManager::with_default();
        let d = mgr.authorize(&Action::send_input("s1", "sudo ls"));
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn policy_manager_default_chain_allows_normal() {
        let mgr = PolicyManager::with_default();
        let d = mgr.authorize(&Action::send_input("s1", "ls -la"));
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn policy_manager_combines_default_and_stub() {
        // DefaultPolicy Allow + StubPolicy Deny → Deny
        let mut mgr = PolicyManager::with_default();
        mgr.add(Box::new(StubPolicy { decision: Decision::Deny, name_str: "BlockAll" }));
        let d = mgr.authorize(&Action::send_input("s1", "ls -la"));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn policy_name_returns_correct_name() {
        let p = DefaultPolicy::new();
        assert_eq!(p.name(), "DefaultPolicy");
    }

    // ── sudo -n 智能放行测试（ADR-0018） ──────────────────────────────

    #[test]
    fn sudo_n_passthrough_allows() {
        let p = DefaultPolicy::new();
        for cmd in [
            "sudo -n ls -la /opt/data",
            "sudo -n true",
            "sudo -n du -sh /opt/data",
            "sudo --non-interactive systemctl status foo",
            "sudo -n stat /opt/data/file",
        ] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Allow, "应 Allow: {cmd}");
        }
    }

    #[test]
    fn sudo_n_passthrough_blocked_by_other_confirm() {
        let p = DefaultPolicy::new();
        // sudo -n rm -rf 仍因 rm -rf confirm 规则被拦
        let d = p.authorize(&Action::send_input("s1", "sudo -n rm -rf /tmp/x"));
        assert_eq!(d, Decision::Confirm);
        // sudo -n rm -rf / 仍因 blocklist 被拦
        let d = p.authorize(&Action::send_input("s1", "sudo -n rm -rf /"));
        assert_eq!(d, Decision::Deny);
    }

    #[test]
    fn sudo_n_passthrough_rejects_chain_constructs() {
        let p = DefaultPolicy::new();
        // 含 ; 链接 → 不放行
        let d = p.authorize(&Action::send_input("s1", "sudo rm /tmp/foo; echo \"sudo -n\""));
        assert_eq!(d, Decision::Confirm, "含 ; 应不豁免");
        // 含 && 链接
        let d = p.authorize(&Action::send_input("s1", "sudo -n foo && sudo bar"));
        assert_eq!(d, Decision::Confirm, "含 && 应不豁免");
    }

    #[test]
    fn sudo_n_passthrough_rejects_non_leading_sudo() {
        let p = DefaultPolicy::new();
        // sudo 非行首 → 不放行
        let d = p.authorize(&Action::send_input("s1", "echo \"sudo -n\""));
        assert_eq!(d, Decision::Confirm, "echo 行含 sudo 应仍 Confirm");
    }

    #[test]
    fn sudo_n_passthrough_rejects_without_n() {
        let p = DefaultPolicy::new();
        // 无 -n 的 sudo 仍 Confirm
        for cmd in ["sudo ls", "sudo apt update", "sudo -i", "sudo rm /tmp/foo"] {
            let d = p.authorize(&Action::send_input("s1", cmd));
            assert_eq!(d, Decision::Confirm, "应 Confirm: {cmd}");
        }
    }

    #[test]
    fn sudo_n_passthrough_rejects_multiple_sudo() {
        let p = DefaultPolicy::new();
        // 行内多个 sudo（即使都有 -n）→ 不放行
        let d = p.authorize(&Action::send_input("s1", "sudo -n ls sudo -n rm"));
        assert_eq!(d, Decision::Confirm);
    }

    // ── PolicyManager approval_mode 短路测试（ADR-0018） ──────────────

    #[test]
    fn policy_manager_unrestricted_skips_confirm_but_not_blocklist() {
        let mgr = PolicyManager::with_default();
        // unrestricted + blocklist (rm -rf /) → Deny（hard deny 不绕过）
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "rm -rf /"),
            ApprovalMode::Unrestricted,
        );
        assert_eq!(d, Decision::Deny);
        // unrestricted + blocklist (mkfs) → Deny
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "mkfs.ext4 /dev/sda1"),
            ApprovalMode::Unrestricted,
        );
        assert_eq!(d, Decision::Deny);
        // unrestricted + blocklist (sudo rm -rf /) → Deny
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "sudo rm -rf /"),
            ApprovalMode::Unrestricted,
        );
        assert_eq!(d, Decision::Deny);
        // unrestricted + confirm (sudo ls) → Allow（跳过 confirm）
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "sudo ls"),
            ApprovalMode::Unrestricted,
        );
        assert_eq!(d, Decision::Allow);
        // unrestricted + confirm (rm -rf /tmp/x) → Allow
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "rm -rf /tmp/x"),
            ApprovalMode::Unrestricted,
        );
        assert_eq!(d, Decision::Allow);
        // unrestricted + normal → Allow
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "ls -la"),
            ApprovalMode::Unrestricted,
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn policy_manager_standard_runs_normal_checks() {
        let mgr = PolicyManager::with_default();
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "rm -rf /"),
            ApprovalMode::Standard,
        );
        assert_eq!(d, Decision::Deny);
        let d = mgr.authorize_with_approval(
            &Action::send_input("s1", "sudo ls"),
            ApprovalMode::Standard,
        );
        assert_eq!(d, Decision::Confirm);
    }

    #[test]
    fn rm_flag_variants_and_no_preserve_root_denied() {
        let p = DefaultPolicy::new();
        assert_eq!(
            p.authorize(&Action::send_input("s1", "rm -rf --no-preserve-root /")),
            Decision::Deny
        );
        assert_eq!(
            p.authorize(&Action::send_input("s1", "rm -r -f /")),
            Decision::Deny
        );
        assert_eq!(
            p.authorize(&Action::send_input("s1", "rm -rf /*")),
            Decision::Deny
        );
        assert_eq!(
            p.authorize(&Action::send_input("s1", "chmod -R 0777 /")),
            Decision::Deny
        );
    }

    #[test]
    fn benign_reboot_and_dev_null_not_false_positive_denied() {
        let p = DefaultPolicy::new();
        assert_eq!(p.authorize(&Action::send_input("s1", "last reboot")), Decision::Allow);
        assert_eq!(
            p.authorize(&Action::send_input("s1", "dd if=/dev/zero of=/dev/null bs=1M count=1")),
            Decision::Allow
        );
        assert_eq!(
            p.authorize(&Action::send_input("s1", "dd if=/dev/zero of=/dev/sda bs=1M count=1")),
            Decision::Deny
        );
    }

    #[test]
    fn sftp_upload_exact_etc_and_sudo_n_nested_sudo_require_confirm() {
        let p = DefaultPolicy::new();
        assert_eq!(
            p.authorize(&Action::SftpTransfer {
                direction: TransferDirection::Upload,
                local: "/tmp/x".into(),
                remote: "/etc".into(),
            }),
            Decision::Confirm
        );
        assert_eq!(
            p.authorize(&Action::send_input("s1", "sudo -n sh -c \"sudo id\"")),
            Decision::Confirm
        );
        assert_eq!(
            p.authorize(&Action::send_input("s1", "sudo -n sleep 10 &")),
            Decision::Confirm
        );
    }
}
