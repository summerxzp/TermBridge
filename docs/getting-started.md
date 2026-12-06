# Getting Started

从零到第一个远程命令，5 分钟完成。

## 1. 安装

### 方式 A：npm 全局安装（推荐）

```bash
npm install -g @summerxzp/termbridge-mcp
```

一次安装同时获得 `termbridge-mcp`（MCP server）和 `termbridge`（CLI）。若只想零安装试用，也可在 MCP 配置中直接使用 `npx -y @summerxzp/termbridge-mcp@latest`。

### 方式 B：一行安装脚本（无需 Node.js）

```bash
# Linux (x86_64) & macOS (Apple Silicon)
curl -fsSL https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.sh | sh
```

```powershell
# Windows (x86_64)
irm https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.ps1 | iex
```

### 方式 C：手动下载预构建二进制

从 [Releases](../../releases) 下载对应平台压缩包，解压后得到三个二进制（保持同目录）：

| 文件 | 用途 |
|------|------|
| `termbridge-mcp` | MCP server（AI Agent 入口） |
| `termbridge` | 人类管理员 CLI |
| `termbridge-auth-helper` | 首次认证密码输入 helper |

将目录加入 `PATH` 即可。

### 方式 D：从源码构建

```bash
git clone <repo-url> TermBridge
cd TermBridge
cargo build --release
```

产物在 `target/release/`，把该目录加入 `PATH`，或复制到已有 PATH 目录。

> macOS / Linux 产物无 `.exe` 后缀，使用方式相同。

## 2. 验证安装

```bash
termbridge doctor
```

`termbridge doctor` 会一键检查二进制路径、`termbridge-mcp`、`termbridge-auth-helper`、远端 `agentd`、OpenSSH、`~/.ssh/config`、`hosts.toml`、`SKILL.md` 版本及运行中的 MCP 实例。

## 3. 配置 SSH Host

在 `~/.ssh/config` 中添加目标服务器：

```sshconfig
Host my-server
    HostName 192.0.2.171
    User root
    Port 22
    IdentityFile ~/.ssh/id_ed25519
```

验证 TermBridge 能识别：

```bash
termbridge hosts
# 应输出：my-server  192.0.2.171
```

> 如果没有 `~/.ssh/id_ed25519`，`bootstrap_host` 会自动生成。

## 4. 配置 MCP 客户端

将 TermBridge 注册到你的 AI 客户端。配置模板见 [`examples/mcp/`](../examples/mcp/)。

**标准配置**（PATH 方式，推荐）：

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

**客户端配置文件位置**：

| 客户端 | 位置 |
|--------|------|
| Claude Code | `~/.claude/claude_desktop_config.json` 或项目 `.mcp.json` |
| Codex | 项目 `.mcp.json` |
| OpenCode | 项目 `.mcp.json` 或 `~/.config/opencode/mcp.json` |
| Trae | 项目 `.mcp.json` |

配置后重启客户端，应能看到 `list_hosts`、`open_session`、`send_input` 等工具。

## 5. 安装 Agent Skill（推荐，一行同步）

```bash
termbridge skill install          # 自动探测并安装内置 SKILL.md 到本地 AI 客户端目录
termbridge skill status           # 检查已安装版本是否与当前二进制一致
```

也可以用 `--client claude|codex|cursor|trae|opencode|agents|all` 或 `--project` 指定目标位置。此外，`termbridge-mcp` 已通过 MCP Resource `termbridge://skill` 直接暴露完整协议，未手工装文件也能被客户端读取。

## 6. 配置 Host Policy（可选）

如果某些 host 有特殊的安全/运维约束（如生产机不允许部署 daemon、临时机器只用密码不部署 key），可创建 `hosts.toml` 声明 per-host 默认偏好。**多数用户可跳过此步**——无配置时所有 host 走默认（key 认证 + standard session），行为与 0.1.x 一致。

| 平台 | 路径 |
|---|---|
| Linux / macOS | `~/.config/termbridge/hosts.toml` |
| Windows | `%APPDATA%\TermBridge\hosts.toml` |

```toml
# 生产机：纯 SSH，不部署 daemon
[hosts.prod]
auth = "key"
session = "standard"

# 临时机：每次输密码，不部署 key（bootstrap_host 也不会改这里）
[hosts."192.168.1.180"]
auth = "password"
session = "standard"
```

> IP / 点号别名必须加引号（`[hosts."192.168.1.180"]`），否则 TOML 解析为嵌套表，策略静默失效。

两个维度：

| 字段 | 值 | 含义 |
|---|---|---|
| `auth` | `key` / `password` / `auto` | 认证方式偏好。`auto` 等价 `key`。`password` 每次 `open_session` 弹密码，不持久化、不部署 key |
| `session` | `standard` / `persistent` | 是否允许部署远端 daemon。`standard` = 纯 SSH，断开即丢 |

**注意**：`auth=password + session=persistent` 不支持，会在弹密码前返回 `InvalidArgument`。

优先级：显式工具参数 > host policy > system default。即 `hosts.toml` 里写了 `session = "standard"`，Agent 仍可用 `open_session(persistent=true)` 显式覆盖。

查看当前配置：

```bash
termbridge policy              # 全部已配置 host
termbridge policy prod         # 单 host 有效值 + 修改提示
```

完整设计见 [ADR-0017](../docs/adr/0017-host-connection-policy.md)。

## 7. 首次连接（Happy Path）

第一次连接某主机时，需要部署 SSH 公钥。让 Agent 调用 `bootstrap_host`：

```
你: 帮我连接 my-server

Agent: list_hosts → 确认 my-server 可见
Agent: bootstrap_host(host="my-server")
       → 弹出密码输入（按环境自动选择，ADR-0019：
          Windows CredUI / Linux zenity·kdialog·yad / macOS osascript
          / TERMBRIDGE_ASKPASS 程序 / headless 终端提示）
       → 用户输入密码（等待上限默认 5 分钟，超时返回 timed_out）
       → 公钥部署 + key 认证验证
       → 返回 bootstrapped

Agent: open_session(host="my-server", persistent=true, name="work")
       → 返回 session_id

Agent: send_input + read_output 执行命令
```

之后所有连接直接 `open_session`，SSH key 免密，不再需要密码。

## 8. 验证可用

让 Agent 执行一个简单命令：

```
你: 在 my-server 上执行 whoami

Agent: open_session(host="my-server")
       send_input(session_id, "whoami\n")
       read_output(session_id, wait_for="$")  # 等 prompt
       close_session(session_id)
```

输出 `root`（或对应用户名）即表示链路通畅。

## 常见问题

### `termbridge-auth-helper` 找不到

确保它与 `termbridge-mcp` 在同一目录，或设置环境变量：

```bash
# Windows PowerShell
$env:TERMBRIDGE_AUTH_HELPER = "C:\path\to\termbridge-auth-helper.exe"

# Linux / macOS
export TERMBRIDGE_AUTH_HELPER=/path/to/termbridge-auth-helper
```

### `bootstrap_host` 返回 `bootstrap_failed`

公钥已部署但 key 重连验证失败。检查远端：

- `sshd_config` 中 `PubkeyAuthentication` 是否为 `yes`
- `~/.ssh` 权限是否为 `700`，`~/.ssh/authorized_keys` 是否为 `600`
- SELinux / home 目录权限

### `list_hosts` 为空

检查 `~/.ssh/config` 是否存在且包含 `Host` 条目。TermBridge 通过 `ssh -G` 解析，不支持 Match 指令。

### MCP 客户端看不到工具

- 确认 `termbridge-mcp` 在 `PATH` 中（终端运行 `termbridge-mcp --version` 应成功）
- 或使用绝对路径配置（见 [`examples/mcp/README.md`](../examples/mcp/README.md)）
- 重启 MCP 客户端

## 下一步

- 阅读 [SKILL.md](../skills/termbridge/SKILL.md) 了解 Agent 操作规则
- 阅读 [ADR-0013](adr/0013-agent-terminal-protocol.md) 了解 Protocol 设计动机
- 使用 `persistent=true` 体验跨 MCP 重启的 session 保活
