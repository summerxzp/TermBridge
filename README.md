<div align="center">

# TermBridge

**Remote Terminal Runtime for AI Agents**

为 AI Agent 提供持久、可恢复、具有明确执行语义的远程终端运行时

[![release](https://img.shields.io/github/v/release/summerxzp/TermBridge?label=release&colorB=blue)](https://github.com/summerxzp/TermBridge/releases/latest)
[![license](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-blue)](https://github.com/summerxzp/TermBridge)

**简体中文** | [English](README.en.md)

</div>

---

TermBridge 是一个 MCP（Model Context Protocol）server，通过 stdio 与 AI 客户端（TraeCode / Claude Code / Codex / OpenCode 等）通信。它不是 Ansible、不是 playbook 引擎，而是给 Agent 提供一个**稳定、可编程、安全**的远程 Terminal Runtime。

## 核心特性

- **纯 SSH 优先**：默认通过系统 `~/.ssh/config` + SSH Agent / IdentityFile 连接，远端零安装
- **首次连接引导**：`bootstrap_host` 工具通过平台原生凭据对话框一次性输入密码，自动部署公钥，后续全部免密（密码永不进入 LLM context）
- **完整 Terminal 语义**：PTY byte stream + cursor + `wait_for` + 4 种读取模式，不是屏幕快照
- **SFTP 文件/目录传输**：单文件原子写、目录递归、路径策略防越界
- **Persistent Runtime（可选）**：opt-in 部署远端 daemon，支持 session 跨 MCP 重启保活、detach/attach
- **Host Policy（ADR-0017）**：per-host 连接策略配置（`hosts.toml`），声明认证方式偏好（key / password / auto）与 session 持久化偏好（standard / persistent）。无配置时行为与 0.1.x 完全一致
- **Agent Terminal Protocol**：ADR-0013 定义的 7 条规则，确保 Agent 正确处理 completion / timeout / disconnect / TUI
- **跨平台**：Windows x64 / Linux x64 主力验证，提供 macOS Apple Silicon CI 预构建包，CLI + GUI + MCP 三种消费者
- **安全边界严格**：host key 严格校验、密码脱敏日志、SFTP 路径策略、凭据不进 MCP schema

## 安装

### 方式一：npm 全局安装（日常主力，推荐）

一次安装同时把 `termbridge-mcp`（MCP server）和 `termbridge`（人类管理员 CLI：`doctor` / `skill install` / `session approve`）装入 `PATH`，启动快且支持离线：

```bash
npm install -g @summerxzp/termbridge-mcp
termbridge doctor          # 一键检查 SSH / auth-helper / agentd / hosts.toml / SKILL.md
termbridge skill install   # 自动探测并安装/同步 SKILL.md 到你的 AI 客户端
```

接入 MCP 客户端（一行命令或写入 JSON）：

```bash
# Claude Code
claude mcp add termbridge -- termbridge-mcp

# OpenAI Codex CLI
codex mcp add termbridge -- termbridge-mcp
```

或手动添加到 MCP 配置（Cursor / Trae / OpenCode / Claude Desktop）：

```json
{
  "mcpServers": {
    "termbridge": {
      "command": "termbridge-mcp",
      "args": []
    }
  }
}
```

### 方式二：npx 零安装（尝鲜 / 自动追最新）

无需全局安装，适合快速体验或固定走最新版本：

```bash
# Claude Code
claude mcp add termbridge -- npx -y @summerxzp/termbridge-mcp@latest

# OpenAI Codex CLI
codex mcp add termbridge -- npx -y @summerxzp/termbridge-mcp@latest
```

```json
{
  "mcpServers": {
    "termbridge": {
      "command": "npx",
      "args": ["-y", "@summerxzp/termbridge-mcp@latest"]
    }
  }
}
```

> 薄主包 `@summerxzp/termbridge-mcp` 通过 `optionalDependencies` 自动匹配当前平台包
> `@summerxzp/termbridge-<os>-<arch>`（win32-x64 / linux-x64 / darwin-arm64，内含完整 release 目录），零 postinstall 下载。
> 未全局安装时，仍可通过 `npx -y -p @summerxzp/termbridge-mcp termbridge <子命令>` 运行 CLI（例如 `doctor` / `skill install` / `session approve <id>`）。

### 方式三：一行安装脚本（无 Node.js 环境）

直接从 GitHub Releases 下载并校验 SHA256，自动安装到 `~/.local/lib/termbridge`（软链至 `~/.local/bin`）或 `%LOCALAPPDATA%\TermBridge\bin`：

```bash
# Linux (x86_64) & macOS (Apple Silicon)
curl -fsSL https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.sh | sh
```

```powershell
# Windows (x86_64, PowerShell)
irm https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.ps1 | iex
```

### 方式四：手动下载预构建二进制

从 [GitHub Release](https://github.com/summerxzp/TermBridge/releases/latest) 下载对应平台的压缩包（与 npm 平台包 1:1 对齐）：

| 平台 | 文件 | 支持级别与兼容性基线 |
|------|------|-----------|
| Windows x86_64 | `termbridge-windows-x86_64.zip` | **主力验证** — Win10+ / Server 2016+，静态 CRT，无需安装 VC++ Redistributable |
| Linux x86_64 | `termbridge-linux-x86_64.tar.gz` | **主力验证** — musl 静态链接，无 glibc / 运行库依赖（Ubuntu / Debian / RHEL / Rocky / Alpine 等） |
| macOS Apple Silicon (M1/M2/M3...) | `termbridge-macos-arm64.tar.gz` | **CI 构建 / 社区验证** — macOS 11+（Big Sur），CI 自动构建并跑通单测，暂无真机实测，欢迎反馈 Issue |

> **Linux 二进制为 musl 静态链接**，不依赖目标机 glibc 或其它运行库。支持标准 DNS 与 `/etc/hosts` 主机名解析；依赖 NSS 特有集成（mDNS `.local`、SSSD/LDAP 企业主机名）的环境请使用标准 DNS 域名或 IP 连接。
>
> **关于其他本地架构**：Linux ARM64 与 macOS Intel (`x86_64`) 主控端当前不单独发布预构建包（Intel Mac 无法运行 arm64 二进制），有需要请按下方「从源码构建」编译。远端目标服务器不受此限制：标准会话支持任意架构 Linux/Unix，`persistent=true` 持久会话内置 `linux-x86_64` 与 `linux-aarch64` 双架构 `agentd`（均在 CI 原生跑通单测）。

解压后包含（归档为扁平结构，文件直接位于解压根目录）：

```
├── termbridge-mcp            MCP server 主入口
├── termbridge                CLI（人类管理员工具：doctor / skill / session / connect）
├── termbridge-auth-helper    凭据 helper（必须与 mcp 同目录）
├── mcp-config.json           MCP 配置模板
├── SKILL.md                  Agent Skill
├── README.txt                快速开始
└── resources/agentd/
    ├── linux-x86_64/         远端 daemon（musl 静态，open_session(persistent=true) 自动部署）
    └── linux-aarch64/        远端 ARM64 daemon（musl 静态，自动按远端架构部署）
```

### 方式五：从源码构建

**前置要求**：
- Rust toolchain（stable，建议 1.75+）
- Windows / Linux / macOS 均可编译（agentd crate 仅 Linux）
- 系统已安装 OpenSSH 并配置 `~/.ssh/config`

```powershell
git clone https://github.com/summerxzp/TermBridge.git
cd TermBridge
cargo build --release -p termbridge -p termbridge-auth-helper --bins
```

## 快速开始

### 第 1 步：配置 SSH Host

在 `~/.ssh/config` 中添加目标服务器：

```sshconfig
Host my-server
    HostName 192.0.2.10
    User root
    Port 22
    IdentityFile ~/.ssh/id_ed25519
```

### 第 2 步：一键自检与安装 Agent Skill

```bash
termbridge doctor                   # 检查二进制 / SSH / auth-helper / agentd / hosts.toml / SKILL.md
termbridge skill install            # 自动探测并安装/同步 SKILL.md 到 Claude / Codex / Cursor / Trae / OpenCode
termbridge skill status             # 检查已安装 SKILL.md 版本是否与二进制一致
```

> 若通过手动解压二进制安装，请保持 `termbridge-auth-helper`、`termbridge-mcp` 与 `resources/` 在同一目录。`termbridge-mcp` 同时通过 MCP Resource `termbridge://skill` 暴露完整操作协议，未手动安装 Skill 文件的客户端也可直接读取。

### 第 3 步：首次连接新服务器

如果目标服务器尚未部署你的 SSH 公钥，让 Agent 调用 `bootstrap_host`：

```
Agent: 我需要连接 my-server，请先 bootstrap。
 工具调用: bootstrap_host({ "host": "my-server" })
 弹出密码输入（见下）
 用户输入密码
 TermBridge 部署公钥 + 验证 key 认证
← 返回: { "status": "bootstrapped", "authentication": "public_key" }
```

之后所有 `open_session` 调用均使用 SSH key 免密连接。

密码输入方式按环境自动选择（ADR-0019），优先不干扰宿主 Agent 的终端：

| 环境 | 输入方式 |
|------|---------|
| Windows | 系统原生凭据对话框（CredUI，用户名可编辑） |
| Linux 桌面 | zenity → kdialog → yad（PATH 中第一个可用的弹密码框，无需预装） |
| macOS | osascript 系统对话框 |
| 任意平台 + `TERMBRIDGE_ASKPASS` | 你指定的 askpass 兼容程序（如 ksshaskpass） |
| headless 服务器 | 终端提示（`/dev/tty`，无回显） |

- 输入等待默认 5 分钟，超时返回 `timed_out`（`TERMBRIDGE_PROMPT_TIMEOUT` 秒可调）
- 全部通道不可用时返回可行动指引（装 zenity / 配 askpass / 用终端），不再误报「用户取消」

> 完整流程见 [docs/getting-started.md](docs/getting-started.md)。

## 工具列表（22 个）

TermBridge 向 MCP 客户端暴露 22 个工具，按功能分类：

> `get_info`（MCP `initialize` 握手返回的 serverInfo 元数据）不是 `tools/list` 中的工具，
> 不计数在内。

### Host 管理

| 工具 | 说明 |
|---|---|
| `list_hosts` | 列出 `~/.ssh/config` 中所有 Host 别名及 hostname |

### Session 生命周期

| 工具 | 参数 | 说明 |
|---|---|---|
| `list_sessions` | （无） | 列出当前 MCP 实例管理的所有本地 session（`session_id` / `host` / `name` / `state` / PTY 尺寸 / `written` / `approval_mode`） |
| `open_session` | `host`, `persistent?`, `rows?`, `cols?`, `name?` | 建立 SSH + PTY session，返回 `session_id`。`persistent=true` 启用远端 daemon 跨重启保活 |
| `send_input` | `session_id`, `data` | 发送文本到 PTY stdin（`\n` 为回车，立即发送不等命令完成） |
| `read_output` | `session_id`, `wait_for?`/`tail_lines?`/`since_cursor?`, `timeout_secs?`, `strip_ansi?` | 读取 PTY 输出，支持 4 种模式：settle / wait_for / tail_lines / since_cursor。`strip_ansi=true` 剥离终端控制序列（CSI/OSC/DCS），RingBuffer 保留 raw bytes 不变。返回含 `session_state` 字段（`ready`/`lost`/`closing`/`closed`），Agent 据此感知断线 |
| `send_control` | `session_id`, `control_key` | 发送控制键：`ctrl+c` / `ctrl+d` / `ctrl+z` / `tab` / `enter` / `escape` |
| `close_session` | `session_id` | 关闭 session（幂等），释放 SSH channel |
| `reconnect_session` | `session_id` | 重连 Lost 状态的 session：重建 SSH + PTY，复用原 session_id。buffer 历史不保留。仅交互式 session 支持（persistent session 用 attach_remote_session） |
| `resize` | `session_id`, `cols`, `rows` | 调整 PTY 尺寸（window_change），支持 TUI 程序随窗口重绘 |

### SFTP 文件操作

| 工具 | 说明 |
|---|---|
| `sftp_transfer` | 单文件 upload / download（download 用原子写：temp + fsync + rename） |
| `sftp_mkdir` | 创建远端目录（mode 为八进制字符串如 `"755"`） |
| `sftp_list` | 列出远端目录内容（名称/类型/大小/权限；支持 `limit`，默认 500，返回 `total_entries` 与 `truncated`） |
| `sftp_remove` | 删除远端文件或目录（`recursive=true` 删目录树，系统目录受保护） |
| `sftp_chmod` | 修改远端文件/目录权限（mode 为八进制字符串如 `"644"`） |
| `sftp_transfer_dir` | 递归上传/下载目录，自动创建目标目录，跳过符号链接，返回传输文件数 |

### 远端环境检测

| 工具 | 说明 |
|---|---|
| `detect_remote_env` | 通过 SSH exec 检测远端 OS（uname）、shell、PATH、已装工具（python/node/rustc/go/docker/git 等），不污染 PTY session |

### Persistent Runtime（可选，opt-in）

| 工具 | 说明 |
|---|---|
| `list_remote_sessions` | 列出远端 daemon 上的所有 session（含已 detach 的） |
| `attach_remote_session` | attach 到远端已存在的 session（跨 MCP 重连） |
| `detach_session` | detach persistent session（保留远端 PTY，释放本地连接） |
| `restart_remote_daemon` | 重新部署并重启远端 `termbridge-agentd`（升级后生效；会终止旧 daemon 上的 session） |

### Observability

| 工具 | 说明 |
|---|---|
| `get_session_timeline` | 获取 session 执行时间线：命令/输出/控制/状态事件的有序列表（含 timestamp + cursor 元数据） |

### 首次认证

| 工具 | 说明 |
|---|---|
| `bootstrap_host` | 部署 SSH 公钥到远端 `authorized_keys`（详见下方专章） |

## bootstrap_host 详解

`bootstrap_host` 是 TermBridge 的安全设计核心，解决"新服务器首次登录的鸡生蛋问题"——没有 key 连不上，连不上没法部署 key。

### 工作流程

```text
bootstrap_host(host)
    │
    ▼
解析 ~/.ssh/config（ssh -G）
    │
    ▼
校验 host key（复用 known_hosts，不自动接受变更）
    ├── 变更 → HOST_KEY_REJECTED（要求人工介入）
    │
    ▼
尝试 SSH Agent 认证
    ├── 成功 → status: already_configured
    │
    ▼
尝试 IdentityFile 认证
    ├── 成功 → status: already_configured
    │
    ▼
无 IdentityFile → 自动生成 ed25519 keypair（~/.ssh/id_ed25519）
    │
    ▼
弹出凭据输入（CredUI / zenity·kdialog·yad / osascript / ASKPASS / tty）
    ├── 用户取消 → status: cancelled
    ├── 等待超时 → status: timed_out（默认 5 分钟）
    │
    ▼
密码 SSH 认证（一次性）
    ├── 失败 → status: authentication_failed
    │
    ▼
部署公钥到远端 ~/.ssh/authorized_keys（幂等：已存在则跳过）
    │
    ▼
关闭密码连接
    │
    ▼
新建连接 + key 认证验证（关键步骤，不能省）
    ├── 失败 → status: bootstrap_failed
    │          （可能原因：sshd PubkeyAuthentication no / SELinux / home 权限）
    │
    ▼
status: bootstrapped
```

### 安全保证

| 属性 | 实现 |
|---|---|
| **密码不进 LLM context** | MCP 工具 schema 中无 `password` / `secret` / `passphrase` 字段 |
| **密码经独立通道** | 凭据对话框由 `termbridge-auth-helper` 独立进程处理，IPC 与 MCP stdio 完全隔离 |
| **密码不持久化** | 认证后立即 `Zeroize`，不写入文件/日志/环境变量 |
| **host key 严格校验** | 复用 ADR-0005 known_hosts 机制，不自动接受变更 |
| **公钥部署幂等** | 部署前检查公钥是否已存在，避免重复写入 |
| **重连验证** | 部署公钥后必须重新用 key 认证成功，才返回 `bootstrapped` |

### 返回状态

| status | 含义 |
|---|---|
| `already_configured` | 已有可用 key 认证（SSH Agent 或 IdentityFile），无需 bootstrap |
| `bootstrapped` | 密码认证 + 公钥部署 + key 验证均成功 |
| `cancelled` | 用户取消密码输入 |
| `timed_out` | 超过等待窗口未响应（默认 5 分钟，`TERMBRIDGE_PROMPT_TIMEOUT` 可调） |
| `authentication_failed` | 密码错误 |
| `bootstrap_failed` | 公钥已部署但 key 重连验证失败（检查 sshd 配置 / 权限 / SELinux） |

## SSH Config 配置建议

TermBridge 通过 `ssh -G` 解析系统 `~/.ssh/config`，支持常用指令：

```sshconfig
# 基本配置
Host prod-server
    HostName 192.0.2.10
    User root
    Port 22
    IdentityFile ~/.ssh/id_ed25519

# 通过跳板机
Host bastion-prod
    HostName 203.0.113.50
    User ops
    ProxyJump bastion.example.com

# 严格 host key 校验（推荐）
Host *
    StrictHostKeyChecking accept-new
    UserKnownHostsFile ~/.ssh/known_hosts
```

**支持**：HostName / User / Port / IdentityFile / ProxyJump / StrictHostKeyChecking / UserKnownHostsFile / IdentitiesOnly / IdentityAgent

**认证优先级**：SSH Agent > IdentityFile > （bootstrap_host 时的密码认证）

## Persistent Runtime（可选）

默认模式下 TermBridge 是纯 SSH：MCP server 退出 → session 丢失。如需 session 跨 MCP 重启保活，使用 `open_session(persistent=true)`：

```text
open_session(host, persistent=true)
    │
    ▼
首次：部署 termbridge-agentd 到远端 ~/.local/share/termbridge/
    │
    ▼
daemon 管理 PTY + OutputBuffer（Unix socket 通信）
    │
    ├── detach_session → 保留远端 PTY，释放本地连接
    │
    └── list_remote_sessions → attach_remote_session → 跨 MCP 重连
```

**约束**（Phase 3）：
- 远端 daemon 崩溃 = session 丢失（无 disk 持久化）
- daemon 单用户模式，socket 权限 0600
- 不开 TCP / HTTP，仅 Unix socket + SSH tunnel

## Host Policy（ADR-0017）

不同 host 有不同的安全/运维约束（开发机 key+persistent、生产机 key+standard、临时机 password+standard）。Host Policy 通过可选配置文件声明 per-host 默认偏好，让 Agent 一次调用就能匹配用户意图。

### 配置文件

| 平台 | 路径 |
|---|---|
| Linux / macOS | `~/.config/termbridge/hosts.toml`（XDG） |
| Windows | `%APPDATA%\TermBridge\hosts.toml` |

文件**可选**——不存在时所有 host 走 system default（auth=auto 等价 key-only、session=standard），行为与 0.1.x 完全一致。

### 字段

```toml
[hosts.prod]
auth = "key"           # key | password | auto（auto 等价 key-only）
session = "standard"   # standard | persistent
allowed_remote_paths = ["/srv/app", "/var/log/myapp"]  # 可选：限制 SFTP 远端路径（支持 ~）

[hosts."192.168.1.180"]   # IP / 点号别名必须加引号，否则 TOML 解析为嵌套表
auth = "password"
session = "standard"
```

> 支持按需热重载：修改或修复 `hosts.toml` 后下一次调用自动生效，无需重启 `termbridge-mcp`。

| auth | session | 用途 |
|---|---|---|
| key / auto | standard | 纯 SSH，普通开发/生产/安全环境 |
| key / auto | persistent | TermBridge 最佳体验 |
| password | standard | 临时/遗留/受限机器（每次 open_session 弹密码，不部署 key） |
| password | persistent | **不支持**，在弹密码前返回 `InvalidArgument`（不做静默降级） |

### 优先级

```
explicit tool argument  >  host policy  >  system default
```

例：`[hosts.prod] session = "standard"` 时，`open_session(host="prod", persistent=true)` 仍走 persistent（显式参数优先）。host policy 只是默认值，不是约束。

### 不可变原则

Host Policy = 用户意图。`bootstrap_host` 成功**不修改** hosts.toml，只返回 `hint` 建议用户手动切换；TermBridge 永不作为连接/认证/session 操作的副作用隐式修改配置。

### CLI 常用命令

```bash
termbridge doctor                       # 一键诊断本机环境（二进制/SSH/凭据/agentd/hosts.toml/SKILL.md）
termbridge skill install                # 一键安装或同步内置 SKILL.md 到 AI 客户端目录
termbridge skill status                 # 检查各客户端 SKILL.md 版本同步状态
termbridge hosts                        # 列出 ~/.ssh/config 中发现的 Host
termbridge policy [host]                # 查看已配置 host 的连接策略
termbridge mcp list                     # 列出本机运行中的 termbridge-mcp 实例
termbridge session list                 # 列出 MCP server 当前管理的 session
termbridge session approve <session_id> # 人工批准某 session 放行 confirm 级命令（hard-deny 仍生效）
termbridge connect <host>               # 进入人类管理员交互式 PTY 终端
```

> 设计动机与完整否决项见 [ADR-0017](docs/adr/0017-host-connection-policy.md)。

## 安全模型

| 维度 | 策略 |
|---|---|
| **Host Key** | 严格校验 known_hosts，变更拒绝，不自动接受（ADR-0005 §2） |
| **SSH 认证** | 优先 SSH Agent / IdentityFile，密码仅 bootstrap 一次性使用（ADR-0009） |
| **密码隔离** | 密码经独立 helper process IPC，不进 MCP arguments / LLM context |
| **日志脱敏** | tracing 日志自动 redact 密码 / token / key 等敏感字段（ADR-0005 §3） |
| **SFTP 路径策略** | 本地路径白名单 `[cwd, $TEMP/termbridge]` + 环境变量 `TERMBRIDGE_ALLOWED_LOCAL_PATHS` 追加；远端 scope：per-host `hosts.toml allowed_remote_paths`（支持 `~`）优先，否则 `TERMBRIDGE_ALLOWED_REMOTE_PATHS`，否则不缩小 SSH 账号权限；远端 realpath 解析防 `../` 越界 + 操作分级 guardrail（`~/.ssh/authorized_keys` 与 `/proc`/`/sys` 写/建/删硬拒，authorized_keys 只能走 `bootstrap_host`）（ADR-0005 §4） |
| **下载原子写** | 临时文件 + fsync + rename，避免半写文件被误读 |

## 消费者

TermBridge Runtime 支持三种消费者，全部遵守 Agent Terminal Protocol（ADR-0013）：

| 消费者 | 入口 | 适用场景 |
|--------|------|----------|
| **MCP** | `termbridge-mcp` | AI Agent（TraeCode / Claude Code / Codex / OpenCode）|
| **CLI** | `termbridge` | 人类管理员，raw mode PTY，支持 vim/top/htop |
| **GUI** | Tauri v2 + React + xterm.js | 可视化终端，Host/Session 管理 |

## 架构决策记录（ADR）

| ADR | 主题 | 状态 |
|---|---|---|
| [0001](docs/adr/0001-build-strategy-and-core-crates.md) | Build Strategy & Core Crates | Accepted |
| [0002](docs/adr/0002-mcp-transport-stdio-only.md) | MCP Transport: stdio only | Accepted |
| [0003](docs/adr/0003-output-buffer-strategy.md) | Output Buffer Strategy | Accepted |
| [0004](docs/adr/0004-remote-persistent-runtime.md) | Remote Persistent Runtime Architecture | Accepted |
| [0005](docs/adr/0005-security-model.md) | Security Model | Accepted (Amended by 0009) |
| [0006](docs/adr/0006-openssh-config-via-ssh-g.md) | OpenSSH Config via `ssh -G` | Accepted |
| [0007](docs/adr/0007-proxyjump-strategy.md) | ProxyJump Strategy | Accepted |
| [0008](docs/adr/0008-scope-boundary.md) | Scope Boundary | Accepted |
| [0009](docs/adr/0009-bootstrap-host-and-credential-provider.md) | bootstrap_host + CredentialProvider | Accepted |
| [0010](docs/adr/0010-session-reconnect.md) | Session 断线感知 + 手动重连 | Accepted |
| [0011](docs/adr/0011-input-semantics-and-execution-safety.md) | send_input 语义 + 执行安全 | Accepted |
| [0012](docs/adr/0012-execution-state-and-completion-protocol.md) | 执行语义契约（9 大契约） | Accepted |
| [0013](docs/adr/0013-agent-terminal-protocol.md) | Agent Terminal Protocol（7 条规则） | Accepted |
| [0014](docs/adr/0014-phase7-consumer-roadmap.md) | Phase 7 消费者路线图 | Accepted |
| [0015](docs/adr/0015-provider-api-freeze.md) | Provider API 冻结 | Accepted |
| [0016](docs/adr/0016-runtime-freeze.md) | Runtime Freeze | Accepted |
| [0017](docs/adr/0017-host-connection-policy.md) | Host Connection Policy | Accepted |
| [0018](docs/adr/0018-local-control-plane.md) | Local Control Plane | Accepted |
| [0019](docs/adr/0019-unix-credential-prompt-fallback.md) | Unix Credential Prompt Fallback | Accepted |
| [0020](docs/adr/0020-platform-binary-compatibility-baseline.md) | Platform Binary Compatibility Baseline | Accepted |

## 项目结构

```text
TermBridge/
├── src/                              # 主 crate
│   ├── domain/                       # 领域抽象（CredentialProvider / Provider / Session / Timeline）
│   ├── application/                  # 业务逻辑（BootstrapHost / Sessions / Hosts）
│   ├── infrastructure/               # 基础设施（SSH / SFTP / Credential / DaemonProto）
│   ├── transport/mcp/                # MCP server（rmcp）
│   └── bin/termbridge.rs             # 人类管理员 CLI
├── crates/
│   └── termbridge-auth-helper/       # 独立凭据 helper（跨平台）
├── agentd/                           # 远端 daemon（Linux only）
├── gui/                              # Tauri v2 + React + xterm.js
├── skills/termbridge/SKILL.md        # Agent Skill（同时内嵌至二进制与 MCP Resource）
├── packaging/npm-platform/           # npm 主包与平台包构建脚本
├── scripts/                          # 无 Node 一行安装脚本（install.sh / install.ps1）
├── server.json                       # 官方 MCP Registry 清单
├── examples/mcp/                     # MCP 配置模板
└── docs/adr/                         # 架构决策记录（ADR-0001 ~ ADR-0020）
```

## 路线图

| Phase | 主题 | 状态 |
|---|---|---|
| Phase 0 | 原型验证（MCP / SSH PTY / ssh config） | ✅ 完成 |
| Phase 1 | Interactive Session（SSH + PTY + SFTP 基础） | ✅ 完成 |
| Phase 2 | SFTP 扩展（mkdir / list / remove / chmod） | ✅ 完成 |
| Phase 3 | Remote Persistent Runtime（daemon + detach/attach） | ✅ 完成 |
| Phase 4 | Observability（Timeline） | ✅ 完成 |
| Phase 5 | Remote Workspace（SFTP 目录递归 + 环境检测） | ✅ 完成 |
| Phase 6 | Execution State + Reconnect + Agent Terminal Protocol | ✅ 完成 |
| Phase 7 | CLI + 跨平台 + GUI + Provider API Freeze | ✅ 完成 |
| Phase 8 | Adoption / Bootstrap（Skill + 开箱即用 + Dogfooding） | ✅ 完成 |
| [ADR-0016](docs/adr/0016-runtime-freeze.md) | **Runtime Freeze** | ✅ 冻结 |
| 未来 | Local / Docker / WSL Provider、Playbook、高级 GUI | 规划中 |

> **边界声明**（ADR-0008）：TermBridge 是 Remote Terminal Runtime，不是 AI Ops Platform。不负责 config validation / playbook / service orchestration / desired state。编排层属未来独立项目。

## 验证矩阵

| 测试套件 | 结果 |
|---|---|
| P0 执行语义（ADR-0012） | 33/33 ✅ |
| T17 attach/cursor 边界 | 8/8 ✅ |
| Cross-restart E2E | 5/5 ✅ |
| T16 resize | 6/6 ✅ |
| 单元测试（`termbridge` + `agentd` + `auth-helper`） | 516/516 ✅ |

## 许可证

[MIT](LICENSE)
