//! 日志脱敏层（§5.5 正则规则）。
//!
//! 应用于 tracing 日志输出（stderr），防止 PTY 输出中的密码 / token / 私钥
//! 泄露到日志。规则：
//!   1. key=value / key: value 凭证（行尾脱敏）
//!   2. HTTP Authorization header
//!   3. PEM 私钥块（跨行）
//!   4. URL userinfo 密码（scheme://user:password@host，修复 P3-4）
//!   5. mysql / mysqldump 命令行 -pPASSWORD

use std::io::{self, Write};
use std::sync::OnceLock;

use regex::Regex;
use tracing_subscriber::fmt::MakeWriter;

// 脱敏正则，进程级编译一次复用（OnceLock 避免每次调用重新编译）。
static RE_CREDENTIAL: OnceLock<Regex> = OnceLock::new();
static RE_AUTHORIZATION: OnceLock<Regex> = OnceLock::new();
static RE_PEM_KEY: OnceLock<Regex> = OnceLock::new();
static RE_URL_USERINFO: OnceLock<Regex> = OnceLock::new();
static RE_CLI_PASSWORD: OnceLock<Regex> = OnceLock::new();

fn credential_re() -> &'static Regex {
    RE_CREDENTIAL.get_or_init(|| {
        // 1. key=value / key: value 凭证：匹配到行尾，整段替换为 [REDACTED]。
        //    捕获组 1 保留 key 前缀（含分隔符），便于回填。
        Regex::new(
            r"(?i)((?:password|passwd|secret|token|api[_-]?key|access[_-]?key|auth[_-]?token)\s*[=:]\s*)[^\n]+",
        )
        .expect("脱敏正则 RE_CREDENTIAL 编译失败")
    })
}

fn authorization_re() -> &'static Regex {
    RE_AUTHORIZATION.get_or_init(|| {
        // 2. HTTP Authorization header：Bearer/Basic/Token 后的凭证替换为 [REDACTED]。
        Regex::new(r"(?i)(Authorization:\s*(?:Bearer|Basic|Token)\s+)\S+")
            .expect("脱敏正则 RE_AUTHORIZATION 编译失败")
    })
}

fn pem_key_re() -> &'static Regex {
    RE_PEM_KEY.get_or_init(|| {
        // 3. PEM 私钥块（含 PKCS#8 `-----BEGIN PRIVATE KEY-----`、RSA/EC/OPENSSH/PGP
        //    以及被日志截断缺 END 尾部的半块私钥，C6）。
        Regex::new(
            r"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY(?: BLOCK)?-----[\s\S]*?(?:-----END (?:[A-Z0-9 ]+ )?PRIVATE KEY(?: BLOCK)?-----|$)",
        )
        .expect("脱敏正则 RE_PEM_KEY 编译失败")
    })
}

fn url_userinfo_re() -> &'static Regex {
    RE_URL_USERINFO.get_or_init(|| {
        // 4. URL userinfo 密码（修复 P3-4）：postgres://root:hunter2@db/x 等。
        //    RFC 3986：authority 中的 userinfo 在最后一个 '@' 之前，约定 user:password
        //    按第一个 ':' 切分（组 1 保留 scheme://user）。密码段贪婪匹配到 '@'
        //    前的一切（可含 '@'，如 ssh://deploy:P@ss@host），但不越过 authority
        //    边界 '/'、'?'、'#' 与空白——因此 host:port、路径、无密码 URL 不受影响。
        Regex::new(r"(?i)([a-z][a-z0-9+.\-]*://[^/\s:@?#]+):([^/?#\s]+)@")
            .expect("脱敏正则 RE_URL_USERINFO 编译失败")
    })
}

fn cli_password_re() -> &'static Regex {
    RE_CLI_PASSWORD.get_or_init(|| {
        // 5. 命令行密码参数：mysql/mysqldump -pPASS、sshpass -p PASS、curl -u/--user CRED、
        //    redis-cli -a PASS、通用 --password PASS
        Regex::new(
            r"(?i)(\b(?:mysql|mysqldump)\b[^\n]*?\s-p|\bsshpass\b[^\n]*?\s-p\s*|\bcurl\b[^\n]*?\s(?:-u|--user)\s+|\bredis-cli\b[^\n]*?\s-a\s+|--password\s+)(\S+)",
        )
        .expect("脱敏正则 RE_CLI_PASSWORD 编译失败")
    })
}

/// 对输入字符串应用全部脱敏规则，返回脱敏后的字符串。
///
/// 顺序：先 PEM 私钥块（跨行，避免被行级正则切碎），再凭证 key=value，
/// 再 Authorization header，最后 URL userinfo 与命令行密码（只脱敏行内
/// 剩余的 URL/CLI 密码段，保留 user 与 host 便于排障）。
pub fn redact(input: &str) -> String {
    let s = pem_key_re().replace_all(input, "[REDACTED PRIVATE KEY]");
    let s = credential_re().replace_all(&s, "${1}[REDACTED]");
    let s = authorization_re().replace_all(&s, "${1}[REDACTED]");
    let s = url_userinfo_re().replace_all(&s, "${1}:[REDACTED]@");
    let s = cli_password_re().replace_all(&s, "${1}[REDACTED]");
    s.into_owned()
}

/// 包装 stderr 的 writer，对写入的字节流按行缓冲并应用脱敏。
///
/// tracing fmt layer 输出是字节流，单条日志可能跨多次 `write` 调用。
/// 按行缓冲（以 `\n` 为界）确保每条日志完整后再脱敏，避免正则因行被截断而失效。
/// 残余未带换行符的尾部内容在 `flush` 时一并脱敏写出。
pub struct RedactingWriter {
    line_buf: Vec<u8>,
    sink: io::Stderr,
}

impl RedactingWriter {
    pub fn new() -> Self {
        Self {
            line_buf: Vec::new(),
            sink: io::stderr(),
        }
    }
}

impl Write for RedactingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // tracing MakeWriter 为每条日志事件新建一个 RedactingWriter，写完即 Drop/flush：
        // 整条事件在 flush/Drop 时一次性脱敏，防止多行 PEM 私钥被按行切碎导致正文泄露（C6）。
        // 仅在异常超大缓冲（>64 KiB）时提前按行刷新以防 OOM。
        self.line_buf.extend_from_slice(bytes);
        if self.line_buf.len() > 64 * 1024 {
            if let Some(pos) = self.line_buf.iter().rposition(|&b| b == b'\n') {
                let remaining = self.line_buf.split_off(pos + 1);
                let to_write = std::mem::replace(&mut self.line_buf, remaining);
                let redacted = redact(&String::from_utf8_lossy(&to_write));
                self.sink.write_all(redacted.as_bytes())?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.line_buf.is_empty() {
            let redacted = redact(&String::from_utf8_lossy(&self.line_buf));
            self.sink.write_all(redacted.as_bytes())?;
            self.line_buf.clear();
        }
        self.sink.flush()
    }
}

impl Drop for RedactingWriter {
    fn drop(&mut self) {
        // 丢弃前刷出残余缓冲（若 tracing 未显式 flush，避免末尾日志丢失）
        let _ = self.flush();
    }
}

/// `MakeWriter` 实现：每次创建一个新的 `RedactingWriter`。
///
/// tracing-subscriber 对每条日志事件调用 `make_writer` 获取 writer，
/// 写完该事件后丢弃。单条日志的完整内容（含尾部 `\n`）会在该 writer 生命周期内
/// 到达，因此 per-instance 的行缓冲即可正确工作。
#[derive(Default)]
pub struct RedactingMakeWriter;

impl RedactingMakeWriter {
    pub fn new() -> Self {
        Self
    }
}

impl<'a> MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_password_assignment() {
        assert_eq!(redact("password=secret123"), "password=[REDACTED]");
    }

    #[test]
    fn redacts_authorization_bearer() {
        assert_eq!(
            redact("Authorization: Bearer abc.def.ghi"),
            "Authorization: Bearer [REDACTED]"
        );
    }

    #[test]
    fn redacts_pem_private_key() {
        let input = "-----BEGIN RSA PRIVATE KEY-----\n\
                     MIIEpAIBAAKCAQEA1234567890abcdef\n\
                     -----END RSA PRIVATE KEY-----";
        assert_eq!(redact(input), "[REDACTED PRIVATE KEY]");
    }

    #[test]
    fn keeps_normal_text_intact() {
        assert_eq!(redact("echo hello"), "echo hello");
        // 普通日志不应被误脱敏：host= 不在 key 名单内
        assert_eq!(
            redact("ssh connecting host=203.0.113.200"),
            "ssh connecting host=203.0.113.200"
        );
    }

    #[test]
    fn redacts_multiple_secrets_across_lines() {
        let input = "password=p1\ntoken=t1\nAuthorization: Bearer xyz789";
        let result = redact(input);
        assert_eq!(
            result,
            "password=[REDACTED]\ntoken=[REDACTED]\nAuthorization: Bearer [REDACTED]"
        );
    }

    #[test]
    fn redacts_all_secrets_in_single_line() {
        // [^\n]+ 贪婪到行尾：password= 之后整行被脱敏，p1 和 t1 均不残留
        let result = redact("password=p1 token=t1");
        assert!(!result.contains("p1"));
        assert!(!result.contains("t1"));
        assert!(result.contains("[REDACTED]"));
    }

    #[test]
    fn redact_is_case_insensitive() {
        assert_eq!(redact("Password: SecretValue"), "Password: [REDACTED]");
        assert_eq!(
            redact("AUTHORIZATION: BEARER mytoken"),
            "AUTHORIZATION: BEARER [REDACTED]"
        );
    }

    #[test]
    fn redacts_various_credential_keys() {
        assert_eq!(redact("api_key=abc"), "api_key=[REDACTED]");
        assert_eq!(redact("api-key=abc"), "api-key=[REDACTED]");
        assert_eq!(redact("access_key=abc"), "access_key=[REDACTED]");
        assert_eq!(redact("auth_token=abc"), "auth_token=[REDACTED]");
        assert_eq!(redact("secret: abc"), "secret: [REDACTED]");
    }

    // ── 修复 P3-4：URL userinfo 密码 ─────────────────────────────────

    #[test]
    fn redacts_postgres_url_userinfo() {
        assert_eq!(
            redact("postgres://root:hunter2@db/x"),
            "postgres://root:[REDACTED]@db/x"
        );
    }

    #[test]
    fn redacts_https_url_userinfo() {
        assert_eq!(
            redact("https://user:token@host"),
            "https://user:[REDACTED]@host"
        );
    }

    #[test]
    fn redacts_ssh_url_with_at_in_password() {
        // RFC 3986：userinfo 终止于最后一个 '@'——密码 "P@ss" 整体被脱敏
        assert_eq!(
            redact("ssh://deploy:P@ss@host"),
            "ssh://deploy:[REDACTED]@host"
        );
    }

    #[test]
    fn redacts_url_userinfo_keeps_user_and_path() {
        // 只脱敏密码段：scheme / user / host / 端口 / 路径保留，便于排障
        assert_eq!(
            redact("connecting to mysql://app:s3cret@db.internal:3306/appdb?ssl=true"),
            "connecting to mysql://app:[REDACTED]@db.internal:3306/appdb?ssl=true"
        );
    }

    #[test]
    fn urls_without_password_stay_intact() {
        assert_eq!(redact("https://example.com/path"), "https://example.com/path");
        // 只有 user 无密码
        assert_eq!(
            redact("ssh://git@github.com/user/repo.git"),
            "ssh://git@github.com/user/repo.git"
        );
        // host:port 不是 userinfo
        assert_eq!(redact("http://host:8080/x"), "http://host:8080/x");
        // file:// 无 authority 主体
        assert_eq!(redact("file:///var/log/x"), "file:///var/log/x");
    }

    #[test]
    fn redacts_mysql_cli_password() {
        assert_eq!(
            redact("mysql -u root -phunter2"),
            "mysql -u root -p[REDACTED]"
        );
        assert_eq!(
            redact("mysqldump -h db --single-transaction -ps3cret db > dump.sql"),
            "mysqldump -h db --single-transaction -p[REDACTED] db > dump.sql"
        );
        // -p 后带空格 = 交互式提示，行内无密码，不应误改
        assert_eq!(
            redact("mysql -u root -p -h db"),
            "mysql -u root -p -h db"
        );
        // 非密码类短选项不受影响
        assert_eq!(redact("cp -p a b"), "cp -p a b");
    }

    #[test]
    fn redacts_pkcs8_and_truncated_pem_private_keys() {
        let pkcs8 = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----";
        assert_eq!(redact(pkcs8), "[REDACTED PRIVATE KEY]");

        let truncated = "log: -----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAA";
        assert_eq!(redact(truncated), "log: [REDACTED PRIVATE KEY]");
    }

    #[test]
    fn redacts_sshpass_and_curl_user_passwords() {
        assert_eq!(
            redact("sshpass -p supersecret ssh user@host"),
            "sshpass -p [REDACTED] ssh user@host"
        );
        assert_eq!(
            redact("curl -u alice:s3cret https://example.com"),
            "curl -u [REDACTED] https://example.com"
        );
    }
}
