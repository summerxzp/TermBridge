# TermBridge 项目 Review 报告（Windows & Linux 主场景）

- **日期**：2026-12-06
- **基线版本**：`v0.3.4`（`master @ 28bfa16`）
- **状态**：✅ 全部 4 批次（P0 / P1 / P2）已完成修复并通过验证（`termbridge` 444/444、`termbridge-auth-helper` 16/16 + 8/8、`termbridge-agentd` 48/48、`--bins` & `node --check` 零告警）
- **审计范围**：核心 Runtime（SSH / SFTP / Persistent / OutputBuffer / ANSI Strip / Policy / Control Plane / MCP Server）、`termbridge-auth-helper`、远端 `agentd`、CLI、npm 打包与 CI/Release、`SKILL.md` 与文档
- **验证标准**：所有问题均已对照当前源码逐条核实（剔除 v0.3.1–v0.3.4 已修复项），聚焦 **Windows** 与 **Linux** 日常高频使用场景下的真实缺陷、安全隐患和可优化点。

> v0.3.1–v0.3.4 在二进制兼容性（Linux musl 静态链接 / Windows 静态 CRT）、Windows Control IPC（Named Pipe + 用户 SID DACL）、ADR-0019 多级凭据 fallback 等方向已经打下了扎实基础。本次复查发现的新问题主要集中在：**新引入模块（ADR-0019 / 控制面 / 平台包）的边界细节**、**`agentd` 持久会话的核心可用性缺陷**、**Windows 路径/SSH/凭据生态陷阱**，以及 **AI Agent 实际调用链路的契约漂移**。

---

## 一、P0 — 主场景直接失效 / 严重泄漏 / 高危安全

这些问题在 Windows 或 Linux 常规使用中会稳定复现，作为第一批次优先修复。

| # | 平台 | 问题 | 关键位置 | 实际影响与修复要点 |
|---|---|---|---|---|
| **P0-1** | `Linux` | **Auth Helper 急切求值，一次弹 2–3 个密码框** | [linux.rs](../crates/termbridge-auth-helper/src/platform/linux.rs#L38-L44) | `for (name, result) in [("zenity", zenity(&prompt)), ("kdialog", kdialog(&prompt)), ("yad", yad(&prompt))]` 在进入循环前就把三个函数全部执行完。装了多个工具的 Linux 桌面/WSLg 上，用户输完或点取消仍会连续弹后续对话框。<br>**修复**：数组存函数指针 `fn(&str) -> DialogResult`，循环体内惰性调用。 |
| **P0-2** | `Linux` | **`kill_helper` 发的是 `SIGKILL` 而非 `SIGTERM`，`signal_guard` 完全失效** | [helper.rs](../src/infrastructure/credential/helper.rs#L251-L260) | 注释误以为 `Child::start_kill()` 发 `SIGTERM`，实际 Tokio 的 `start_kill()` 在 Unix 上调用 `SIGKILL`。超时触发时 `signal_guard` 永远不会执行：GUI 弹窗变成**孤儿窗口**，`/dev/tty` 提示导致终端**永久停留在无回显 raw 模式**。<br>**修复**：`#[cfg(unix)]` 下先 `libc::kill(pid, SIGTERM)`，等待 `KILL_GRACE` 超时后再 `child.kill().await`；同时在 `signal_guard.rs` 配合子进程 `setpgid(0, 0)` 按进程组 `-pid` 清理（防 `TERMBRIDGE_ASKPASS` 包装脚本留孙进程）。 |
| **P0-3** | `Win+Linux` | **Persistent 会话 `send_control` 对 `Ctrl+C/D/Z` 100% 失败** | [daemon_proto.rs](../src/infrastructure/daemon_proto.rs#L220-L229)<br>[rpc.rs](../agentd/src/rpc.rs#L320-L328) | 客户端 `ControlKey` 用 `#[serde(rename_all = "snake_case")]` 序列化为 `"ctrl_c"`/`"ctrl_d"`/`"ctrl_z"`，而 `agentd` 手写匹配 `"ctrl+c"`/`"ctrl+d"`/`"ctrl+z"`，每次都报 `未知 control: ctrl_c`。<br>**修复**：`agentd/src/rpc.rs` 同时兼容 `"ctrl_c"` 与 `"ctrl+c"`（或复用协议 serde + alias），补客户端↔RPC 联合单测。 |
| **P0-4** | `Win+Linux` | **`agentd` `Pty::spawn` 漏调 `TIOCSCTTY`，持久会话无控制终端** | [pty.rs](../agentd/src/pty.rs#L103-L119) | 子进程 `dup2(slave, 0/1/2)` 后调用 `setsid()` 却从未 `ioctl(slave, TIOCSCTTY, 0)`，且未兜底 `TERM`。所有 Linux 持久会话均无 controlling terminal：`bash` 报 `no job control`、`Ctrl+C/Z` 无法送达前台任务、`resize` 不发 `SIGWINCH`、`/dev/tty` 报 `ENXIO`（破坏 `sudo`/`less`/`vim`/`ssh`）。<br>**修复**：子进程顺序改为 `close(master)` → `setsid()` → `ioctl(slave, TIOCSCTTY, 0)` → `dup2(0/1/2)` → `if slave > 2 { close(slave) }`，缺 `TERM` 时设 `xterm-256color`。 |
| **P0-5** | `Win+Linux` | **`DaemonClientInner` `Arc` 循环引用，永久泄漏 SSH 连接与远端 `agentd proxy`** | [persistent.rs](../src/infrastructure/persistent.rs#L150-L167), [L207-L225](../src/infrastructure/persistent.rs#L207-L225) | `DaemonClientInner` 持有 `write: Mutex<WriteHalf>`，`reader_loop` 又持有 `Arc<DaemonClientInner>`：`reader_loop` 等远端 EOF → 远端 `agentd proxy` 等客户端关 `WriteHalf` → `WriteHalf` 等 `Arc` 归零，形成死锁环。每次 `list_remote_sessions` / `detach` / `close` / `restart_remote_daemon` 都永久泄漏一条 SSH 连接 + 一个远端 `agentd proxy` 进程。<br>**修复**：把 `WriteHalf`（或 `Option<WriteHalf>`）与 `reader_task: JoinHandle` 移到外层 `DaemonClient`，在 `Drop` 中释放 `WriteHalf` 并 `abort` reader。 |
| **P0-6** | `Win+Linux` | **远端 `agentd` 自动升级完全失效** | [daemon_proto.rs](../src/infrastructure/daemon_proto.rs#L25)<br>[protocol.rs](../agentd/src/protocol.rs#L22)<br>[persistent.rs](../src/infrastructure/persistent.rs#L1503-L1544) | ① `BUILD_VERSION` 两处都硬编码 `"0.1.0"`（而非 `env!("CARGO_PKG_VERSION")`），永不触发 `NeedsUpgrade`；② 即使触发，`ensure_agentd_copy` 见到旧缓存 `local.is_file()` 直接返回，从不用新发布包的 `bundled` 刷新，甚至还会把新版本号写进远端 `agentd.version` 覆盖旧二进制。<br>**修复**：`BUILD_VERSION = env!("CARGO_PKG_VERSION")`；存在同目录 `bundled` 时优先使用或按版本号隔离缓存（`agentd/<version>/termbridge-agentd`），且复制改原子临时文件+重命名。 |
| **P0-7** | `Win+Linux` | **两条核心 Agent / 人工操作指令直接写错** | [SKILL.md](../skills/termbridge/SKILL.md#L127), [L166-L167](../skills/termbridge/SKILL.md#L166-L167)<br>[termbridge.rs](../src/bin/termbridge.rs#L74-L88)<br>[sessions.rs](../src/application/sessions.rs#L1376) | ① `SKILL.md` 5 处教 Agent 传 `send_control("ctrl_c")` / `"ctrl_d"`，但服务端 `ControlKey::from_name` 只认 `"ctrl+c"` / `"ctrl+d"`，必报 `INVALID_ARGUMENT`。<br>② 运行时错误与 `SKILL.md` 均提示人类运行 `termbridge session approve <id>`，但 clap 枚举生成的是单级命令 `termbridge session-approve <id>`（`mcp-list`/`session-list` 同理），用户直接报 `unrecognized subcommand 'session'`。<br>**修复**：`ControlKey::from_name` 兼容 `ctrl_c`/`ctrl+c` 并修正 `SKILL.md`；CLI 改嵌套子命令 `termbridge mcp list` / `termbridge session list\|approve` 并保留旧横杠名作隐藏 alias。 |
| **P0-8** | `Win+Linux` | **SFTP 远端 `~` 展开端到端失效** | [sftp.rs](../src/infrastructure/sftp.rs#L818-L828)<br>[path_policy.rs](../src/application/path_policy.rs#L244-L315)<br>[sessions.rs](../src/application/sessions.rs#L608-L616) | ① `SftpProvider::home()` 调 `canonicalize("~")` 发送标准 `SSH_FXP_REALPATH`（OpenSSH `sftp-server` 不展开 `~`，返回 `NO_SUCH_FILE`），而非 `russh-sftp` 提供的 `expand_path("~")` / 回退 `canonicalize(".")`；② `check_remote_access` 返回 `Result<(), TermError>` 丢弃展开结果，`sessions.rs` 仍把原始 `"~/foo"` 传给 SFTP（`upload_dir` 甚至会在远端建出字面名为 `~` 的目录）。<br>**修复**：`home()` 先 `expand_path("~")` 失败回退 `canonicalize(".")`；`check_remote_access` 返回展开后的规范远端路径供 SFTP 操作使用；`needs_home` 仅检查前缀 `~` / `~/` 而非 `.contains('~')`（避免破坏 `file.txt~`）。 |
| **P0-9** | `Linux` | **Control IPC `/tmp/termbridge` 多用户 DoS、`0700` 死代码与 Token TOCTOU** | [server.rs](../src/transport/control/server.rs#L81-L91), [L461-L465](../src/transport/control/server.rs#L461-L465)<br>[instance.rs](../src/transport/control/instance.rs#L58-L91), [L170-L185](../src/transport/control/instance.rs#L170-L185) | ① `server.rs:82` 先用默认 umask（`0755`）建目录，随后 `instance.rs:60` 检查 `!parent.exists()` 恒假，导致 `chmod 0700` 成死代码；② 无 `XDG_RUNTIME_DIR` 时 `server.rs` 硬编码 `/tmp/termbridge` 而 `instance.rs` 用 `temp_dir()`（`TMPDIR` 时分离），且非 UID 隔离导致多用户冲突/抢占；③ 含明文 128-bit token 的 `mcp-*.json` 先 `fs::write`（`0644`）再 `chmod 0600` 存在读取窗口；④ `XDG_RUNTIME_DIR=""` 拼接出 `/termbridge/...`。<br>**修复**：统一目录函数，回退 `temp_dir()/termbridge-<euid>`，以 `DirBuilderExt::mode(0o700)` 创建并校验 `uid == geteuid()` 与非 symlink；discovery 文件用 `OpenOptions::create_new(true).mode(0o600)` 原子创建。 |
| **P0-10** | `Win+Linux` | **`bootstrap_host` 追加公钥缺换行，破坏 `authorized_keys`** | [bootstrap.rs](../src/application/bootstrap.rs#L279-L284), [L304-L311](../src/application/bootstrap.rs#L304-L311) | `read_public_key` `trim()` 去掉尾换行后直接 base64 追加到 `~/.ssh/authorized_keys`，既没有补前导换行（若原文件末行无 `\n` 直接粘连破坏两条 key 致验证失败），也没写尾换行（破坏后续追加的 key）。<br>**修复**：部署命令确保非空文件末字符为换行后再写入 `format!("{public_key}\n")` 的 base64。 |

---

## 二、P1 — 平台专属陷阱、功能缺陷与安全缺口

### 2.1 Windows 主场景问题

1. **`ssh -G` `userknownhostsfile` 无引号拆分破坏带空格用户名** — [sshconfig.rs](../src/infrastructure/sshconfig.rs#L180-L188), [L269-L297](../src/infrastructure/sshconfig.rs#L269-L297)
   - OpenSSH `ssh -G` 输出 `userknownhostsfile` 时会自动去掉引号（如 `C:\Users\John Doe\.ssh\known_hosts`）。`split_quoted_tokens` 按空格拆成 `C:\Users\John` 与 `Doe\.ssh\known_hosts`，导致 host key 校验恒失败，TOFU 模式下甚至尝试往 `C:\Users\John` 写入。
   - **修复**：对无引号路径按盘符/根目录边界（` [A-Za-z]:[\//]`, ` /`, ` ~/`）切分；顺带兼容 `globalknownhostsfile` 与 `hostkeyalias`。

2. **Git Bash（MSYS2）下 `HOME=/c/Users/...` 破坏密钥发现与生成** — [sshconfig.rs](../src/infrastructure/sshconfig.rs#L167-L222), [bootstrap.rs](../src/application/bootstrap.rs#L245-L268), [hosts.rs](../src/application/hosts.rs#L112-L116)
   - 三处都优先读 `HOME` 再读 `USERPROFILE`。在 Git Bash / 部分 Windows IDE 终端下 `HOME=/c/Users/...`：`sshconfig.rs` 先 `normalize_msys_path` 再 `expand_tilde`，把 `~/.ssh/id_ed25519` 展开成 Windows 无法打开的 `/c/Users/...`；且 `expand_tilde` 未处理 `~\`；`bootstrap` 中 `ssh-keygen` 无 `.stdin(Stdio::null())` 和超时，若密钥已存在会卡在 `Overwrite (y/n)?` 挂死 MCP。
   - **修复**：Windows 上优先 `dirs::home_dir()` / `USERPROFILE`（或对 `HOME` 做 MSYS 归一化），`expand_tilde` 支持 `~\` 并在展开后再归一化；`ssh-keygen` 加 `Stdio::null()` + `kill_on_drop(true)` + 超时。

3. **Windows CredUI 四处边界缺陷** — [windows.rs](../crates/termbridge-auth-helper/src/platform/windows.rs#L26-L105)
   - ① `user_wide.len().min(user_buf.len())` 在用户名 ≥256 UTF-16 码元时覆盖末尾 NUL 字节，向 Win32 传入无 NUL 终止缓冲（应为 `USER_BUF_LEN - 1`）；
   - ② 失败提示明确告知用户可配置 `TERMBRIDGE_ASKPASS`，但 Windows 分支**根本没有读取** `TERMBRIDGE_ASKPASS`；
   - ③ 用户留空用户名时返回 `Some("")`（Linux 返回 `None`），破坏调用方 `unwrap_or_else(|| host.user)` 回退；留空密码未按 `Cancelled` 处理；
   - ④ `GetForegroundWindow()` 可能拿到其他提权进程的 HWND，存在跨进程 UIPI/模态问题。

4. **Windows Control Plane（Named Pipe & PID 检测）安全与稳定性缺陷** — [server.rs](../src/transport/control/server.rs#L181-L213), [L684](../src/transport/control/server.rs#L684); [instance.rs](../src/transport/control/instance.rs#L204-L222); [termbridge.rs](../src/bin/termbridge.rs#L605), [L679-L688](../src/bin/termbridge.rs#L679-L688)
   - `pipe_mode` 缺少 `PIPE_REJECT_REMOTE_CLIENTS`（Windows 默认允许经 SMB 远程连接命名管道）；`connect()` 失败重试同一破损实例可能空转，而新建下一实例瞬时失败会直接终止整个 accept 循环；`HELLO` 拒绝响应后未 `flush()` 直接关闭句柄易触发 `ERROR_BROKEN_PIPE`；读写行无长度上限和超时。
   - `is_pid_alive` 手写 FFI 用了 1 字节 Rust `bool` 代替 4 字节 Win32 `BOOL`（`windows-sys` 已在依赖中）；`OpenProcess` 对**已退出但仍有句柄引用**的进程仍返回成功（漏调 `GetExitCodeProcess == STILL_ACTIVE`）；遇到 `ERROR_ACCESS_DENIED`（如管理员启动的 MCP + 普通 CLI）返回 `false`，导致 `list_instances()` **误删存活实例的 discovery 文件**。
   - `termbridge mcp-list` 截取 endpoint 末段前 8 字符，Windows 上所有管道 `termbridge-mcp-...` 全部打印成 **`"termbrid"`**，导致 `--instance` 无法区分实例。

5. **Windows 本地路径策略与 `download_dir` 兼容问题** — [path_policy.rs](../src/application/path_policy.rs#L86-L89), [L198-L217](../src/application/path_policy.rs#L198-L217), [L402-L414](../src/application/path_policy.rs#L402-L414); [sftp.rs](../src/infrastructure/sftp.rs#L597-L642), [L739-L774](../src/infrastructure/sftp.rs#L739-L774)
   - `contains_null` 在 Windows 下用 `to_string_lossy().contains('\u{fffd}')`，而 `\0` 是合法 UTF-8 不会变成 `U+FFFD`（完全漏检 `\0`），且 `check_local` 对 `canonicalize` 的**所有**错误（包括 `InvalidInput`/`PermissionDenied`）都回退检查父目录，放行含 `\0` 路径（应改 `encode_wide().any(|u| u == 0)` 且仅 `ErrorKind::NotFound` 回退）。
   - 启动时不存在的白名单目录（`TERMBRIDGE_ALLOWED_LOCAL_PATHS`）保留无 `\\?\` 前缀，后续文件 `canonicalize` 返回 `\\?\C:\...`，Rust `Path::starts_with` 认为前缀不等且大小写敏感，导致合法目录永久被拒。
   - `validate_local_entry_name` 漏检 Win32 非法字符 `< > " | ? *` 及 `"CON .txt"` 形式保留名，Linux 远端含这些字符的文件会导致整个 `download_dir` fail-fast 中断，而非记入 `skipped`；NTFS 大小写冲突文件（如 `README.md` / `readme.md`）会静默互相覆盖。

6. **Windows CLI 交互终端按键缺陷** — [termbridge.rs](../src/bin/termbridge.rs#L321-L497)
   - Windows 上欧系键盘 `AltGr` 会发 `CONTROL | ALT`，被误加 `0x1b` 前缀；F1–F12 与 `Ctrl+[/\/]/^/_/@` 全部被丢弃（影响 `htop`/`vim`）；`event_thread` 忽略 `poll/read` 的 `Err`，stdin EOF 时 100% CPU 死循环；缺 RAII raw mode guard；`connect`/`attach` 未接入 `HostPolicyResolver` 与 `CredentialProvider`。

---

### 2.2 Linux 主场景问题

1. **`/dev/tty` 密码输入破坏 Backspace 且 `SIGWINCH` 导致截断密码** — [tty.rs](../crates/termbridge-auth-helper/src/platform/tty.rs#L46-L75)
   - 关闭 `ICANON` 后逐字节读取，未处理退格键 `0x7f`/`0x08`（按退格纠错会把 `0x7f` 写进密码）、`Ctrl+U`/`Ctrl+D`，且任何 `Err`（含终端缩放触发的 `EINTR`）直接 `break` 提交已读的半截密码；`bytes` 缓冲未 `Zeroize`。
   - 另：[prompt_cmd.rs](../crates/termbridge-auth-helper/src/platform/prompt_cmd.rs#L126-L130) 的 `FAST_FAIL (2s)` 会把用户在 2 秒内按 Esc/点取消（退出码 1、无 stderr）误判为 `Unavailable` 并级联到下一弹窗甚至 `/dev/tty`（抢占宿主 Agent TUI）；`run_askpass` 漏了 `.stdin(Stdio::null())`。

2. **Unix Socket 永久残留 + MCP 退出不清理会话与信号** — [main.rs](../src/main.rs#L82-L109), [server.rs](../src/transport/control/server.rs#L428-L433), [instance.rs](../src/transport/control/instance.rs#L138-L156)
   - `InstanceRegistry::drop` 与过期清理只删 `.json`，**从不删 `.sock`**，每次运行永久残留一个 `mcp-<pid>-<rand>.sock`。
   - `termbridge-mcp` 未注册 `SIGTERM`/`SIGINT`（及 Windows `ctrl_c`）处理，被 MCP 客户端发 `SIGTERM` 结束时不跑 `Drop`（同时泄漏 `.json` 和 `.sock`）；即便走 stdin EOF 正常退出，也不会优雅 `detach` persistent 会话或 `close` SSH 会话。
   - `is_pid_alive` 在 Unix 上：`EPERM` 误判死亡并删除他权限/提权存活实例的 discovery 文件；`pid == 0` 传给 `kill(0, 0)` 恒返回存活。

3. **`agentd` Linux 运行时四处隐患** — [rpc.rs](../agentd/src/rpc.rs#L58-L64), [main.rs](../agentd/src/main.rs#L96-L202), [session.rs](../agentd/src/session.rs#L438-L456), [persistent.rs](../src/infrastructure/persistent.rs#L1031-L1204)
   - **Socket 权限竞态**：`UnixListener::bind` 后才 `chmod 0600`，且无 `XDG_RUNTIME_DIR` 时（非交互 SSH exec 常无此变量）父目录 `~/.local/share/termbridge` 以 `0755` 创建，存在同机其他用户抢连窗口（应 `0700` 父目录 + `umask`/`SO_PEERCRED` 校验）。
   - **`agentd proxy` 卡死 / 丢尾部响应**：`tokio::io::stdin()` 占阻塞线程池，daemon 先退出时 `#[tokio::main]` 析构会无限等 `read(0)` 阻塞线程；stdin 先 EOF 时直接取消 `to_stdout` 丢在途响应。
   - **并发部署/启动竞态 + `EINTR` 误杀**：固定远端临时名 `{remote_bin}.termbridge-tmp` 且无 per-host 锁；`agentd bootstrap` 无 `flock` 且 3s 就绪轮询超时后仍打印成功 JSON 并退出 0；`pty_read_loop` 未忽略 `ErrorKind::Interrupted` (`EINTR`)，信号中断直接将活会话标为 `Lost`；`agentd serve` 未监听 `SIGTERM` 清理子进程与 pid/sock 文件；`PtyWriter::send`（≤5s）/ `Session::close`（≤2.2s）阻塞在 Tokio worker 线程中。
   - **ARM64 (`aarch64`) 远端未检测**：直接把 `linux-x86_64` 二进制上传并写 `agentd.version`，导致 `Exec format error (126)` 且后续持续误判为 `Stopped`；另 `persistent.rs` 远端路径未加引号且硬编码 `/bin/bash` 与 POSIX 语法，在 `fish`/`csh`/Alpine 等主机失败。

---

### 2.3 跨平台核心运行时、SSH、SFTP 与安全问题

1. **`OutputBuffer` / `read_output` / `ANSI Strip` 关键缺陷**
   - **`read_with_settle` 溢出损坏游标 + 内存抖动**（[output.rs](../src/domain/output.rs#L590-L650)）：输出超过 1 MiB 后 `mark + out.len()` 落后于真实 `written`，后续调用重复吐 1 MiB 历史；且每 50ms 克隆并比较至多 1 MiB，应改由已有 `written_tx` watch 驱动 + 返回真实 `new_cursor` 单调更新。
   - **`wait_for` `match_pattern` 双重 Bug**（[output.rs](../src/domain/output.rs#L677-L702)）：正则 `re.find(s)` 返回 `None` 时漏写 `return None`，直接落入 `find_subslice` 字面匹配；且缓冲区含**任意 1 字节**非法/被截断 UTF-8 时跳过正则，导致正则永久超时（应改 `regex::bytes::Regex`）。此外 `wait_for` 在匹配**之后**才做 `strip_ansi`，导致带颜色输出无法命中纯文本模式；每次 `written_rx.changed()` 全量重扫且用锁外 `written()` 推进游标可能漏字节。
   - **畸形 CSI 吞掉后续全部输出 & `since_cursor` 切碎 UTF-8**（[ansi_strip.rs](../src/domain/ansi_strip.rs#L68-L75), [L139-L156](../src/domain/ansi_strip.rs#L139-L156); [output.rs](../src/domain/output.rs#L254-L275), [L471-L486](../src/domain/output.rs#L471-L486)）：`consume_csi` 未区分「末尾截断」与「非法字节」，遇到畸形 CSI 直接 `i = input.len()` 清空后面所有输出；64KB 分页按原始字节切分，把跨界中文/制表符切碎成 `U+FFFD`；`StripCarry` 溢出断续后永久锁死无法重新 arm。

2. **会话生命周期与 `reconnect_session` / `detach` 缺陷**
   - **`PersistentTerminalHandle::detach()` 重试坏死**（[persistent.rs](../src/infrastructure/persistent.rs#L706-L713), [L783-L791](../src/infrastructure/persistent.rs#L783-L791)）：RPC 前先 `closed.swap(true)`，RPC 失败后重试 `detach` 或改调 `close_session` 均静默返回 `Ok(())`，永久泄漏远端 PTY。
   - **`PersistentTerminalHandle::read()` 丢尾部输出**（[persistent.rs](../src/infrastructure/persistent.rs#L730-L761)）：`pty_rx` 与 `ev_rx` 无偏 `select!`，命令输出后立即退出时有 ~50% 概率 `pty_exit` 抢先返回 `None` 丢弃尚未读出的尾数据。
   - **`reconnect_session` 四处缺陷**（[sessions.rs](../src/application/sessions.rs#L1071-L1171), [server.rs](../src/transport/mcp/server.rs#L983)）：无视 `auth=password` 策略；未拒绝 `PersistentTerminalHandle` 反而将其静默降级为普通会话；先调 `old_session.close()` 再 `open()`，瞬时失败后把旧会话永久卡死在 `Closed` 且并发重连会泄漏连接；MCP 工具描述声称会 `cd` 恢复工作目录，实际硬编码 `cwd_restored: false`。
   - **其他会话小问题**：`Session::resize` 不更新 `pty_size`（重连/列表拿旧尺寸）；`open_session` 只传 `rows` 或 `cols` 之一会被静默忽略；`Lost` 状态误报 `SESSION_CLOSED (retriable: false)` 而非可恢复的 `SESSION_LOST`。

3. **SSH 认证生态、Keepalive 与超时盲区**
   - **密钥格式局限**（[ssh.rs](../src/infrastructure/ssh.rs#L984-L1005)）：`PrivateKey::read_openssh_file` 拒绝 PEM RSA（如 AWS EC2 `.pem`）、PKCS#8、PPK；加密私钥报不透明错误。应改 `russh::keys::load_secret_key`。
   - **`IdentitiesOnly yes` / `IdentityAgent` 未解析**（[sshconfig.rs](../src/infrastructure/sshconfig.rs#L136-L143), [ssh.rs](../src/infrastructure/ssh.rs#L940-L1130)）：`ssh-agent` 密钥较多（如 1Password/KeePassXC）时先全试完撞 `MaxAuthTries (6)` 断开，再在死连接上试 `IdentityFile`；Windows 硬编码 `\\.\pipe\openssh-ssh-agent` 且未对 `connect_agent` 加短超时（`ERROR_PIPE_BUSY` 会死等耗光 30s）。
   - **缺 `keyboard-interactive` 密码回退**（[ssh.rs](../src/infrastructure/ssh.rs#L966-L976)）：大量禁用 `PasswordAuthentication`、启用 PAM `KbdInteractiveAuthentication` 的 Linux 主机无法密码认证。
   - **Keepalive 与超时遗漏**（[ssh.rs](../src/infrastructure/ssh.rs#L415-L451), [L642-L691](../src/infrastructure/ssh.rs#L642-L691), [L764](../src/infrastructure/ssh.rs#L764), [L1334-L1357](../src/infrastructure/ssh.rs#L1334-L1357), [L1496-L1541](../src/infrastructure/ssh.rs#L1496-L1541); [sshconfig.rs](../src/infrastructure/sshconfig.rs#L78-L92)）：
     - `exec_stream`（所有持久会话通道）**完全没有 keepalive**；交互会话的手动 `keepalive_loop` 跨 10s ping 持锁阻塞 SFTP/exec/close，且 `russh::Handle::send_ping()` 忽略 `RecvError` 导致死连接误判存活，断连时也不清理 `bastion_sessions` → 应直接启用 `russh::client::Config::{keepalive_interval, keepalive_max, nodelay}`。
     - `SshProvider::open` 认证/开 PTY/shell、ProxyJump `direct_tcpip`、`SshTerminalHandle::exec` 读循环、`bootstrap` 部署与 `resize`/`close` 均缺超时；`ssh -G` 缺 `.kill_on_drop(true)`；`read_public_key` 用 `with_extension("pub")` 破坏带点密钥名（`id_ed25519.work` → 误读 `id_ed25519.pub`）；`bootstrap_host` 拒绝 `ProxyJump` 主机。

4. **SFTP / Policy / Redaction 安全边界缺口**
   - **`hard_safety_deny` 绕过**（[path_policy.rs](../src/application/path_policy.rs#L280-L308), [L465-L494](../src/application/path_policy.rs#L465-L494); [sessions.rs](../src/application/sessions.rs#L805-L814)）：`sftp_transfer_dir(Upload)` 只查顶层目录不查子项（上传含 `authorized_keys` 的目录到 `~/.ssh` 可绕过）；Create 回退用未解符号链接的词法路径而非 `parent_canonical + basename`；`ends_with` 未去尾 `/`。
   - **`DefaultPolicy` 绕过与严重误杀**（[policy.rs](../src/application/policy.rs#L35-L322)）：
     - 绕过：SFTP 上传 `/etc`（无尾斜杠）直接 `Allow`；SFTP 策略在 `realpath` 之前运行（符号链接/相对路径绕过）；`rm -rf --no-preserve-root /`、`rm -rf /*` 降级为 Confirm，`rm -r -f /` / `rm --recursive --force /` 直接 **`Allow`**；`sudo -n sh -c "sudo ..."` 绕过 `sudo -n` 白名单；PTY `\r`/行续接 `\`+`\n`/退格 `\x7f` 未归一化。
     - 误杀：`last reboot`、`grep reboot /var/log/syslog`、`dd if=/dev/zero of=/dev/null` 被未锚定正则直接 **`Deny`**（连人工 `Unrestricted` 都放不开）。
   - **日志脱敏漏 PKCS#8 私钥**（[redact.rs](../src/infrastructure/redact.rs#L46), [L106-L119](../src/infrastructure/redact.rs#L106-L119)）：`-----BEGIN [A-Z ]+PRIVATE KEY-----` 要求中间至少 1 字符，**完全漏掉标准 OpenSSL 3 PKCS#8 `-----BEGIN PRIVATE KEY-----`**；`RedactingWriter` 逢 `\n` 即 flush 破坏多行 PEM 匹配；`truncate_for_log(200)` 截掉 `END` 标记也导致泄露；`helper.rs:162` 读密码 JSON 的 `String` 未 `zeroize()`。
   - **SFTP 上传/下载可靠性**（[sftp.rs](../src/infrastructure/sftp.rs#L139-L287), [L665-L728](../src/infrastructure/sftp.rs#L665-L728)）：`upload` 覆盖远端文件会静默重置权限（`0600` 变 `0644`、`0755` 变 `0644`），且 `remove_file` 后 `rename` 失败还会把 `tmp` 删掉造成双丢；`download` 未校验已写字节数 == 远端文件大小；临时文件名无原子序号（同毫秒并发碰撞）且拼在原文件名后易触 `ENAMETOOLONG`/Windows `MAX_PATH`；`check_local`/远端 `Create` 只回溯一层父目录，破坏单文件名 `"out.bin"` 与多级不存在目录的 `sftp_transfer_dir`。

5. **npm 启动器信号与生命周期缺陷** — [launcher.js](../packaging/npm-platform/launcher.js#L35-L37)
   - `spawnSync` 阻塞 Node 事件循环：MCP 客户端发 `SIGTERM` 时不转发给 `termbridge-mcp`（遗留孤儿进程与 SSH 会话）；运行 `termbridge connect` 按 `Ctrl+C` 时 Node 先退出，把用户终端留在破损的 raw mode。应改为异步 `spawn` + 信号转发/退出码还原。

---

## 三、P2 — 性能、体验与工程质量可优化点

### 3.1 性能优化（收益极大）

1. **SFTP 吞吐提升 8×–32×** — [sftp.rs](../src/infrastructure/sftp.rs#L111), [L161](../src/infrastructure/sftp.rs#L161), [L247](../src/infrastructure/sftp.rs#L247)
   - `tokio::io::copy` 内部缓冲仅 **8 KB**，而 `russh-sftp` 每次 `poll_read` 做一次同步 SFTP READ RTT（50ms WAN 上最高仅 ~160 KB/s，传 10 MB 需 64 秒）；且 `SftpSession` 沿用默认 10s 单包超时。
   - **优化**：改为 `tokio::io::copy_buf(&mut BufReader::with_capacity(128 * 1024, src), &mut dst)`（或 256 KB），并调用 `sftp.set_timeout(30)`。
2. **大幅削减 Persistent 会话 SSH 握手次数（5–16 次 → 1–2 次）** — [persistent.rs](../src/infrastructure/persistent.rs#L857-L1452)
   - 目前单次 `open_session(persistent=true)` 建 **5 条**独立 TCP+SSH(+ProxyJump) 连接，首次部署 **11 条**，升级/重启高达 **16 条**（含无人读取结果的 `pgrep -f`、冗余的 `remote_socket_path` 查询、专门开 PTY+shell 只为做 SFTP、以及 `stop_remote_daemon` 无条件 `sleep 1`），高延迟网络慢且易触发 `sshd MaxStartups`/`fail2ban`。
   - **优化**：在探测/部署/重启流程内复用单条 SSH `Handle`（直接 `channel_open_session` + `request_subsystem("sftp")`），移除无用 `pgrep` 与冗余 socket 路径探测（直接取 `agentd bootstrap` 返回的 `socket`），合并远端命令。

### 3.2 AI Agent 与用户使用体验优化

3. **Persistent 会话支持 SFTP 与 `detect_remote_env`** — [sessions.rs](../src/application/sessions.rs#L580-L621), [L844-L875](../src/application/sessions.rs#L844-L875)
   - 当前所有 6 个 SFTP 工具和 `detect_remote_env` 都强转 `SshTerminalHandle`，导致 `persistent=true`（包括 `hosts.toml` 默认 persistent 的主力开发机）上全部报错不可用；同时 `sftp_transfer` 提前 `?` 泄漏 SFTP channel，且 SFTP/`detect_remote_env` 不刷新 `last_activity` 会被 30 分钟 idleReaper 误收割。
   - **优化**：为 `Session` 保留 resolved `Host` 或按需提供独立 SSH SFTP/exec 通道；同时改造 `detect_remote_env` 为 `sh -lc` + `command -v`（兼容 `fish`/`csh` 及无 `which` 的 Debian 12+/RHEL 9/Alpine 镜像，并加载 `~/.cargo/bin` 等用户 PATH）。
4. **保护 AI Agent 上下文窗口 & 补齐缺失工具** — [output.rs](../src/domain/output.rs#L434-L460), [timeline.rs](../src/domain/timeline.rs#L152-L159), [server.rs](../src/transport/mcp/server.rs#L170-L299), [L1033](../src/transport/mcp/server.rs#L1033)
   - `settle`/`tail_lines`/`wait_for` 超时与 `sftp_list` 目前**无输出上限**，一次长日志可能直接返回 1 MiB（~300K tokens）撑爆 Agent 上下文；`TimelineEvent::Output` 逐包记录不合并，一次大输出就会把 1000 条时间线里的命令历史全部挤掉。
   - 建议：① 对所有读模式和 `sftp_list` 施加默认字节/条数上限 + 截断元数据；② 合并相邻 `TimelineEvent::Output`；③ 在 MCP 侧暴露已有的 `list_sessions`（Agent 上下文压缩后能找回活跃 `session_id`）；④ 将 `control_key`/`direction` 改为强类型 `schemars` enum，拒绝互斥 `read_output` 参数组合；⑤ 为 `Lost` 会话增加独立错误码 `SESSION_LOST` 引导重连。
5. **`hosts.toml` 与 `username_store` 体验修复** — [host_policy.rs](../src/application/host_policy.rs#L106-L366), [username_store.rs](../src/infrastructure/username_store.rs#L39-L94)
   - `warn_on_nested_dotted_host_keys` 漏白名单 `"allowed_remote_paths"`，每条合法配置都刷误报 WARN；缺 `#[serde(deny_unknown_fields)]` 导致字段拼写错静默放行；`allowed_remote_paths = []` 回退为 `["/"]` 而非拒绝全部；`hosts.toml` 仅启动加载一次，未实现注释承诺的热重载；别名查表大小写敏感。
   - `username_store` 仅按 `hostname` 索引并覆盖 `ssh -G` 的 `user`，会导致 `alice@10.0.0.1` 或同 IP 不同端口/别名被旧记忆强行覆盖，且固定 `.tmp` 并发写会撞车。
6. **代理支持、更新检查与构建/文档收口**
   - **代理支持**（[Cargo.toml](../Cargo.toml#L86), [update_check.rs](../src/infrastructure/update_check.rs#L39-L80)）：`ureq` 未开 `proxy-from-env`，忽略 `HTTPS_PROXY`/`HTTP_PROXY`；`check_for_updates()` 跑在 `Cli::parse()` 之前（`--version` 也触发写缓存）且短命 CLI 直接杀掉后台线程却已写入 24h 节流戳。
   - **ARM64 Linux 远端支持**：越来越多云服务器/开发机为 `aarch64`（AWS Graviton / Oracle / Apple VM），建议 `release.yml` 增编 `aarch64-unknown-linux-musl` 的 `agentd` 并按远端 `uname -m` 选择部署。
   - **打包与文档一致性**：
     - License 冲突：仓库 `LICENSE`/README 为 `MIT`，但 `packaging/npm-platform/package.json` 及生成脚本标 `Apache-2.0`；平台包与主包声明同名 `bin` 在 `pnpm` 等严格管理器下冲突；遗留 `packaging/npm/` 已漂移可清理或归档。
     - 文档滞后：README 仍写 20 个工具（实际 21 个，漏 `restart_remote_daemon`）、ADR 表止于 0017（漏 0018–0020）、多处 README 仍误称 `agentd` 由 `bootstrap_host` 自动部署。
     - CI 门禁：`release.yml` tag↔`Cargo.toml` 校验应前置为独立 gate job（顺便检 `SKILL.md` 版本）；Windows 静态 CRT 检查需不区分大小写（或用 `dumpbin /imports`）；`ci.yml` 对 `termbridge` musl 应从 `cargo check` 升级为实际链接/单测。

---

## 四、建议修复批次

| 批次 | 聚焦目标 | 包含项 |
|---|---|---|
| **批次 1（立即可修，收益最大）** | 消除日常高频「直接坏掉」与资源泄漏 | P0-1 ~ P0-10（Linux 弹窗急切求值、`kill_helper` SIGTERM、`agentd` `send_control` + `TIOCSCTTY` + `DaemonClientInner` 泄漏 + `BUILD_VERSION` 升级、`SKILL.md`/CLI 命令修正、SFTP `~` 展开、`/tmp/termbridge` 安全、bootstrap 公钥换行） |
| **批次 2（Windows & Linux 稳定性）** | 修补双平台生态陷阱与退出清理 | W1–W5（Windows 空格路径、MSYS HOME、CredUI、Named Pipe/PID、路径策略）、L1–L3（tty 退格/EINTR、`.sock` 清理 + `SIGTERM` 优雅关闭、`agentd` 竞态/ARM64 检测）、npm `launcher.js` 异步信号转发 |
| **批次 3（核心 Runtime & 安全加固）** | 消除边界数据损坏与策略绕过 | `read_with_settle`/`wait_for`/`ansi_strip`/`since_cursor` UTF-8、SSH PEM 密钥/`IdentitiesOnly`/`keyboard-interactive`/内置 keepalive & 超时、`hard_safety_deny`/`DefaultPolicy`/`redact` 补洞、`reconnect_session`/`detach` 状态机修复 |
| **批次 4（性能 & Agent 体验跃升）** | 提速与打磨日常体验 | SFTP 128KB 缓冲提速、Persistent 复用 SSH 握手、Persistent 支持 SFTP/`detect_remote_env`、MCP 输出限流 + `list_sessions`、`hosts.toml` 热重载、`ureq` 代理、ARM64 `agentd`、CI/License/文档收口 |
