<div align="center">

# TermBridge

**Remote Terminal Runtime for AI Agents**

A persistent, recoverable remote terminal runtime with explicit execution semantics for AI Agents

[![release](https://img.shields.io/github/v/release/summerxzp/TermBridge?label=release&colorB=blue)](https://github.com/summerxzp/TermBridge/releases/latest)
[![license](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-blue)](https://github.com/summerxzp/TermBridge)

[简体中文](README.md) | **English**

</div>

---

TermBridge is an MCP (Model Context Protocol) server that communicates with AI clients (TraeCode / Claude Code / Codex / OpenCode) via stdio. It is not Ansible, not a playbook engine — it provides Agents with a **stable, programmable, secure** remote Terminal Runtime.

## Key Features

- **SSH-First**: Connects via system `~/.ssh/config` + SSH Agent / IdentityFile, zero remote installation
- **Bootstrap on First Connect**: `bootstrap_host` tool deploys SSH public key via platform-native credential dialog (password never enters LLM context)
- **Full Terminal Semantics**: PTY byte stream + cursor + `wait_for` + 4 read modes, not screen snapshots
- **SFTP File/Directory Transfer**: Atomic single-file writes, recursive directories, path policy protection
- **Persistent Runtime (optional)**: Opt-in remote daemon for sessions surviving MCP restarts, detach/attach
- **Host Policy (ADR-0017)**: Per-host connection policy config (`hosts.toml`) declaring auth preference (key / password / auto) and session persistence preference (standard / persistent). No config = identical behavior to 0.1.x
- **Agent Terminal Protocol**: 7 rules defined in ADR-0013 ensuring Agents handle completion / timeout / disconnect / TUI correctly
- **Cross-Platform**: Primary support on Windows x64 & Linux x64, plus CI-built macOS Apple Silicon binaries; three consumers (CLI + GUI + MCP)
- **Strict Security Boundary**: Host key strict checking, password redaction in logs, SFTP path policy, credentials excluded from MCP schema

## Installation

### Option 1: Global npm Install (Recommended for Daily Use)

Installs both `termbridge-mcp` (MCP server) and `termbridge` (CLI: `doctor`, `skill install`, `session approve`) into your `PATH` — fast startup and works offline:

```bash
npm install -g @summerxzp/termbridge-mcp
termbridge doctor          # verify SSH, auth helper, agentd, hosts.toml, SKILL.md
termbridge skill install   # auto-detect & sync SKILL.md for your AI client
```

Register with your MCP client:

```bash
# Claude Code
claude mcp add termbridge -- termbridge-mcp

# OpenAI Codex CLI
codex mcp add termbridge -- termbridge-mcp
```

Or add to your MCP config (Cursor / Trae / OpenCode / Claude Desktop):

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

### Option 2: Zero-Install via `npx`

Great for quick trials or always tracking `@latest`:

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

> The thin launcher package `@summerxzp/termbridge-mcp` automatically installs the native platform package
> `@summerxzp/termbridge-<os>-<arch>` (win32-x64 / linux-x64 / darwin-arm64) via `optionalDependencies` — zero postinstall downloads.
> Without a global install, you can still invoke CLI commands via `npx -y -p @summerxzp/termbridge-mcp termbridge <subcommand>` (e.g. `doctor`, `skill install`, `session approve <id>`).

### Option 3: One-Line Installer (Node-Free)

Downloads the release archive from GitHub Releases, verifies SHA256, and installs into `~/.local/lib/termbridge` (symlinked into `~/.local/bin`) or `%LOCALAPPDATA%\TermBridge\bin`:

```bash
# Linux (x86_64) & macOS (Apple Silicon)
curl -fsSL https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.sh | sh
```

```powershell
# Windows (x86_64, PowerShell)
irm https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.ps1 | iex
```

### Option 4: Download Pre-built Binaries

Download the archive for your platform from [GitHub Release](https://github.com/summerxzp/TermBridge/releases/latest) (1:1 aligned with npm platform packages):

| Platform | File | Support Tier & Compatibility Baseline |
|----------|------|------------------------|
| Windows x86_64 | `termbridge-windows-x86_64.zip` | **Primary** — Win10+ / Server 2016+, static CRT — no Visual C++ Redistributable required |
| Linux x86_64 | `termbridge-linux-x86_64.tar.gz` | **Primary** — musl static, no glibc or other runtime library dependency (Ubuntu / Debian / RHEL / Rocky / Alpine, ...) |
| macOS Apple Silicon (M1/M2/M3...) | `termbridge-macos-arm64.tar.gz` | **CI-built / Community** — macOS 11+ (Big Sur); built & unit-tested in CI, not tested on physical Mac hardware (issues welcome) |

> **Linux binaries are statically linked with musl** and require no glibc or other runtime libraries. Standard DNS and `/etc/hosts` hostname resolution are supported; environments relying on NSS-specific integrations (mDNS `.local`, SSSD/LDAP hostnames) should resolve the host via a standard DNS name or IP.
>
> **Other host architectures**: Linux ARM64 and macOS Intel (`x86_64`) host binaries are not pre-built (Intel Macs cannot run `arm64` binaries); please build from source below. Remote target servers have no such restriction: standard SSH sessions work on any Linux/Unix architecture, and persistent sessions (`persistent=true`) bundle both `linux-x86_64` and `linux-aarch64` `agentd` binaries (both built and unit-tested natively in CI).

Archive contents (flat archive — files are extracted directly to the extraction root):

```
├── termbridge-mcp            MCP server main entry
├── termbridge                CLI (human admin tool: doctor / skill / session / connect)
├── termbridge-auth-helper    Credential helper (must be in same directory as mcp)
├── mcp-config.json           MCP config template
├── SKILL.md                  Agent Skill
├── README.txt                Quick start
└── resources/agentd/
    ├── linux-x86_64/         Remote daemon (musl static, auto-deployed by open_session(persistent=true))
    └── linux-aarch64/        Remote ARM64 daemon (musl static, auto-deployed by remote arch)
```

### Option 5: Build from Source

**Prerequisites**:
- Rust toolchain (stable, 1.75+ recommended)
- Windows / Linux / macOS (agentd crate is Linux-only)
- OpenSSH installed with `~/.ssh/config` configured

```bash
git clone https://github.com/summerxzp/TermBridge.git
cd TermBridge
cargo build --release -p termbridge -p termbridge-auth-helper --bins
```

## Quick Start

### Step 1: Configure SSH Host

Add your target server to `~/.ssh/config`:

```sshconfig
Host my-server
    HostName 192.0.2.10
    User root
    Port 22
    IdentityFile ~/.ssh/id_ed25519
```

### Step 2: Run Self-Check & Install Agent Skill

```bash
termbridge doctor                   # verify binary, SSH, auth-helper, agentd, hosts.toml, SKILL.md
termbridge skill install            # auto-detect & sync SKILL.md for Claude / Codex / Cursor / Trae / OpenCode
termbridge skill status             # check whether installed SKILL.md matches binary version
```

> If you extracted binaries manually, keep `termbridge-auth-helper`, `termbridge-mcp`, and `resources/` in the same directory. `termbridge-mcp` also exposes the full protocol as MCP resource `termbridge://skill`, so clients without a local skill file can read it directly.

### Step 3: First Connection to a New Server

If the target server doesn't have your SSH public key yet, have the Agent call `bootstrap_host`:

```
Agent: I need to connect to my-server, please bootstrap first.
 Tool call: bootstrap_host({ "host": "my-server" })
 Password prompt appears (see table below)
 User enters password
 TermBridge deploys public key + verifies key auth
← Returns: { "status": "bootstrapped", "authentication": "public_key" }
```

All subsequent `open_session` calls use SSH key authentication.

The password prompt is chosen per environment (ADR-0019), preferring channels that don't interfere with the host Agent's terminal:

| Environment | Prompt |
|------|---------|
| Windows | Native credential dialog (CredUI, username editable) |
| Linux desktop | zenity → kdialog → yad (first available on PATH, no pre-install needed) |
| macOS | osascript system dialog |
| Any + `TERMBRIDGE_ASKPASS` | Your askpass-compatible program (e.g. ksshaskpass) |
| Headless server | Terminal prompt (`/dev/tty`, no echo) |

- Prompt waits 5 minutes by default; on timeout returns `timed_out` (tunable via `TERMBRIDGE_PROMPT_TIMEOUT` seconds)
- When no channel is available at all, returns an actionable error (install zenity / configure askpass / use a terminal) instead of a misleading "cancelled"

> Full workflow: [docs/getting-started.md](docs/getting-started.md)

## Tool List (22 tools)

TermBridge exposes 22 tools to MCP clients, categorized by function:

> `get_info` (serverInfo metadata returned by the MCP `initialize` handshake) is not a
> `tools/list` tool and is not counted.

### Host Management

| Tool | Description |
|---|---|
| `list_hosts` | List all Host aliases and hostnames from `~/.ssh/config` |

### Session Lifecycle

| Tool | Parameters | Description |
|---|---|---|
| `list_sessions` | (none) | List all local sessions managed by this MCP server instance (`session_id`, `host`, `name`, `state`, PTY size, `written`, `approval_mode`) |
| `open_session` | `host`, `persistent?`, `rows?`, `cols?`, `name?` | Establish SSH + PTY session, returns `session_id`. `persistent=true` enables remote daemon for cross-restart persistence |
| `send_input` | `session_id`, `data` | Send text to PTY stdin (`\n` for Enter, sent immediately without waiting for command completion) |
| `read_output` | `session_id`, `wait_for?`/`tail_lines?`/`since_cursor?`, `timeout_secs?`, `strip_ansi?` | Read PTY output, supports 4 modes: settle / wait_for / tail_lines / since_cursor. `strip_ansi=true` strips terminal control sequences (CSI/OSC/DCS), RingBuffer keeps raw bytes unchanged. Returns `session_state` field (`ready`/`lost`/`closing`/`closed`) for Agent disconnect awareness |
| `send_control` | `session_id`, `control_key` | Send control keys: `ctrl+c` / `ctrl+d` / `ctrl+z` / `tab` / `enter` / `escape` |
| `close_session` | `session_id` | Close session (idempotent), release SSH channel |
| `reconnect_session` | `session_id` | Reconnect Lost session: rebuild SSH + PTY, reuse original session_id. Buffer history not preserved. Interactive sessions only (persistent sessions use `attach_remote_session`) |
| `resize` | `session_id`, `cols`, `rows` | Resize PTY (window_change), supports TUI programs redrawing on window resize |

### SFTP File Operations

| Tool | Description |
|---|---|
| `sftp_transfer` | Single file upload / download (download uses atomic write: temp + fsync + rename) |
| `sftp_mkdir` | Create remote directory (mode as octal string e.g. `"755"`) |
| `sftp_list` | List remote directory contents (name/type/size/permissions; supports `limit`, default 500, returns `total_entries` and `truncated`) |
| `sftp_remove` | Delete remote file or directory (`recursive=true` for directory tree, system directories protected) |
| `sftp_chmod` | Change remote file/directory permissions (mode as octal string e.g. `"644"`) |
| `sftp_transfer_dir` | Recursive directory upload/download, auto-creates target directories, skips symlinks, returns file count |

### Remote Environment Detection

| Tool | Description |
|---|---|
| `detect_remote_env` | Detect remote OS (uname), shell, PATH, installed tools (python/node/rustc/go/docker/git etc.) via SSH exec, without polluting PTY session |

### Persistent Runtime (optional, opt-in)

| Tool | Description |
|---|---|
| `list_remote_sessions` | List all sessions on remote daemon (including detached) |
| `attach_remote_session` | Attach to an existing remote session (cross-MCP reconnect) |
| `detach_session` | Detach persistent session (keeps remote PTY, releases local connection) |
| `restart_remote_daemon` | Redeploy and restart the remote `termbridge-agentd` daemon (applies upgrades; kills sessions attached to the old daemon) |

### Observability

| Tool | Description |
|---|---|
| `get_session_timeline` | Get session execution timeline: ordered list of command/output/control/state events (with timestamp + cursor metadata) |

### First-Time Authentication

| Tool | Description |
|---|---|
| `bootstrap_host` | Deploy SSH public key to remote `authorized_keys` (see dedicated chapter below) |

## bootstrap_host In Detail

`bootstrap_host` is the security design core of TermBridge, solving the "chicken-and-egg problem" of first login to a new server — no key means no connection, no connection means no key deployment.

### Workflow

```text
bootstrap_host(host)
    │
    ▼
Parse ~/.ssh/config (ssh -G)
    │
    ▼
Verify host key (reuse known_hosts, no auto-accept of changes)
    ├── Changed → HOST_KEY_REJECTED (requires manual intervention)
    │
    ▼
Try SSH Agent authentication
    ├── Success → status: already_configured
    │
    ▼
Try IdentityFile authentication
    ├── Success → status: already_configured
    │
    ▼
No IdentityFile → auto-generate ed25519 keypair (~/.ssh/id_ed25519)
    │
    ▼
Pop up credential input (CredUI / zenity·kdialog·yad / osascript / ASKPASS / tty)
    ├── User cancels → status: cancelled
    ├── Timed out    → status: timed_out (default 5 min)
    │
    ▼
Password SSH authentication (one-time)
    ├── Failure → status: authentication_failed
    │
    ▼
Deploy public key to remote ~/.ssh/authorized_keys (idempotent: skip if exists)
    │
    ▼
Close password connection
    │
    ▼
New connection + key auth verification (critical step, cannot skip)
    ├── Failure → status: bootstrap_failed
    │          (possible causes: sshd PubkeyAuthentication no / SELinux / home permissions)
    │
    ▼
status: bootstrapped
```

### Security Guarantees

| Property | Implementation |
|---|---|
| **Password never enters LLM context** | MCP tool schema has no `password` / `secret` / `passphrase` fields |
| **Password via independent channel** | Credential dialog handled by `termbridge-auth-helper` independent process, IPC fully isolated from MCP stdio |
| **Password not persisted** | Immediately `Zeroize`d after authentication, not written to files/logs/env vars |
| **Strict host key verification** | Reuses ADR-0005 known_hosts mechanism, no auto-accept of changes |
| **Idempotent public key deployment** | Checks if public key already exists before deployment, avoids duplicate writes |
| **Reconnection verification** | Must successfully re-authenticate with key after deploying public key before returning `bootstrapped` |

### Return Status

| status | Meaning |
|---|---|
| `already_configured` | Key authentication already available (SSH Agent or IdentityFile), bootstrap not needed |
| `bootstrapped` | Password auth + public key deployment + key verification all succeeded |
| `cancelled` | User cancelled password input |
| `timed_out` | Prompt timed out without response (default 5 min, configurable via `TERMBRIDGE_PROMPT_TIMEOUT`) |
| `authentication_failed` | Wrong password |
| `bootstrap_failed` | Public key deployed but key reconnection verification failed (check sshd config / permissions / SELinux) |

## SSH Config Recommendations

TermBridge parses system `~/.ssh/config` via `ssh -G`, supporting common directives:

```sshconfig
# Basic config
Host prod-server
    HostName 192.0.2.10
    User root
    Port 22
    IdentityFile ~/.ssh/id_ed25519

# Via jump host
Host bastion-prod
    HostName 203.0.113.50
    User ops
    ProxyJump bastion.example.com

# Strict host key checking (recommended)
Host *
    StrictHostKeyChecking accept-new
    UserKnownHostsFile ~/.ssh/known_hosts
```

**Supported**: HostName / User / Port / IdentityFile / ProxyJump / StrictHostKeyChecking / UserKnownHostsFile / IdentitiesOnly / IdentityAgent

**Authentication priority**: SSH Agent > IdentityFile > (password auth during bootstrap_host)

## Persistent Runtime (optional)

By default TermBridge is pure SSH: MCP server exits → session lost. For sessions surviving MCP restarts, use `open_session(persistent=true)`:

```text
open_session(host, persistent=true)
    │
    ▼
First time: deploy termbridge-agentd to remote ~/.local/share/termbridge/
    │
    ▼
daemon manages PTY + OutputBuffer (Unix socket communication)
    │
    ├── detach_session → keep remote PTY, release local connection
    │
    └── list_remote_sessions → attach_remote_session → cross-MCP reconnect
```

**Constraints** (Phase 3):
- Remote daemon crash = session lost (no disk persistence)
- daemon single-user mode, socket permission 0600
- No TCP / HTTP, Unix socket + SSH tunnel only

## Host Policy (ADR-0017)

Different hosts have different security/ops constraints (dev box: key+persistent, prod: key+standard, legacy: password+standard). Host Policy is an optional config file declaring per-host default preferences, so a single Agent call matches user intent.

### Config File

| Platform | Path |
|---|---|
| Linux / macOS | `~/.config/termbridge/hosts.toml` (XDG) |
| Windows | `%APPDATA%\TermBridge\hosts.toml` |

The file is **optional** — when absent, all hosts use system defaults (auth=auto ≡ key-only, session=standard), identical to 0.1.x behavior.

### Fields

```toml
[hosts.prod]
auth = "key"           # key | password | auto (auto ≡ key-only)
session = "standard"   # standard | persistent
allowed_remote_paths = ["/srv/app", "/var/log/myapp"]  # optional: restrict SFTP remote scope (supports ~)

[hosts."192.168.1.180"]   # IP / dotted aliases MUST be quoted, otherwise TOML parses them as nested tables
auth = "password"
session = "standard"
```

> Hot-reloaded on demand: editing or fixing `hosts.toml` takes effect on the next call without restarting `termbridge-mcp`.

| auth | session | Use case |
|---|---|---|
| key / auto | standard | Pure SSH, dev/prod/security-sensitive hosts |
| key / auto | persistent | TermBridge best experience |
| password | standard | Legacy/restricted hosts (open_session prompts password each time, no key deployed) |
| password | persistent | **Unsupported**, returns `InvalidArgument` before prompting (no silent downgrade) |

### Priority

```
explicit tool argument  >  host policy  >  system default
```

Example: with `[hosts.prod] session = "standard"`, `open_session(host="prod", persistent=true)` still uses persistent (explicit wins). Host policy is a default, not an enforcement.

### Immutability Principle

Host Policy = user intent. `bootstrap_host` success **does not modify** hosts.toml — it returns a `hint` suggesting the user switch manually. TermBridge never implicitly mutates host policy as a side effect of connection/auth/session operations.

### Common CLI Commands

```bash
termbridge doctor                       # diagnose local setup (binaries/SSH/helper/agentd/hosts.toml/SKILL.md)
termbridge skill install                # install or sync embedded SKILL.md to your AI client(s)
termbridge skill status                 # check SKILL.md version alignment
termbridge hosts                        # list SSH hosts discovered from ~/.ssh/config
termbridge policy [host]                # show configured per-host policies
termbridge mcp list                     # list running termbridge-mcp instances
termbridge session list                 # list active sessions on the running MCP server
termbridge session approve <session_id> # approve a session to skip confirm guardrails (hard-deny stays enforced)
termbridge connect <host>               # open an interactive human admin PTY terminal
```

> For design rationale and rejected alternatives, see [ADR-0017](docs/adr/0017-host-connection-policy.md).

## Security Model

| Dimension | Policy |
|---|---|
| **Host Key** | Strict known_hosts verification, reject changes, no auto-accept (ADR-0005 §2) |
| **SSH Authentication** | Prefer SSH Agent / IdentityFile, password only for one-time bootstrap (ADR-0009) |
| **Password Isolation** | Password via independent helper process IPC, never enters MCP arguments / LLM context |
| **Log Redaction** | tracing logs auto-redact password / token / key and other sensitive fields (ADR-0005 §3) |
| **SFTP Path Policy** | Local path allowlist `[cwd, $TEMP/termbridge]` + env var `TERMBRIDGE_ALLOWED_LOCAL_PATHS` to append; remote scope: per-host `hosts.toml allowed_remote_paths` (supports `~`) first, else `TERMBRIDGE_ALLOWED_REMOTE_PATHS`, else no restriction beyond the SSH account's own permissions; remote realpath resolution prevents `../` traversal + operation-guardrailed: SFTP write/create/delete/chmod of `~/.ssh/authorized_keys` and `/proc` `/sys` is hard-denied (authorized_keys goes through `bootstrap_host` only) (ADR-0005 §4) |
| **Download Atomic Write** | Temp file + fsync + rename, avoids half-written files being misread |

## Consumers

TermBridge Runtime supports three consumers, all following Agent Terminal Protocol (ADR-0013):

| Consumer | Entry | Use Case |
|----------|-------|----------|
| **MCP** | `termbridge-mcp` | AI Agents (TraeCode / Claude Code / Codex / OpenCode) |
| **CLI** | `termbridge` | Human admins, raw mode PTY, supports vim/top/htop |
| **GUI** | Tauri v2 + React + xterm.js | Visual terminal, Host/Session management |

## Architecture Decision Records (ADR)

| ADR | Topic | Status |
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
| [0010](docs/adr/0010-session-reconnect.md) | Session Disconnect Sensing + Manual Reconnect | Accepted |
| [0011](docs/adr/0011-input-semantics-and-execution-safety.md) | send_input Semantics + Execution Safety | Accepted |
| [0012](docs/adr/0012-execution-state-and-completion-protocol.md) | Execution Semantic Contract (9 contracts) | Accepted |
| [0013](docs/adr/0013-agent-terminal-protocol.md) | Agent Terminal Protocol (7 rules) | Accepted |
| [0014](docs/adr/0014-phase7-consumer-roadmap.md) | Phase 7 Consumer Roadmap | Accepted |
| [0015](docs/adr/0015-provider-api-freeze.md) | Provider API Freeze | Accepted |
| [0016](docs/adr/0016-runtime-freeze.md) | Runtime Freeze | Accepted |
| [0017](docs/adr/0017-host-connection-policy.md) | Host Connection Policy | Accepted |
| [0018](docs/adr/0018-local-control-plane.md) | Local Control Plane | Accepted |
| [0019](docs/adr/0019-unix-credential-prompt-fallback.md) | Unix Credential Prompt Fallback | Accepted |
| [0020](docs/adr/0020-platform-binary-compatibility-baseline.md) | Platform Binary Compatibility Baseline | Accepted |

## Project Structure

```text
TermBridge/
├── src/                              # Main crate
│   ├── domain/                       # Domain abstractions (CredentialProvider / Provider / Session / Timeline)
│   ├── application/                  # Business logic (BootstrapHost / Sessions / Hosts)
│   ├── infrastructure/               # Infrastructure (SSH / SFTP / Credential / DaemonProto)
│   ├── transport/mcp/                # MCP server (rmcp)
│   └── bin/termbridge.rs             # Human admin CLI
├── crates/
│   └── termbridge-auth-helper/       # Independent credential helper (cross-platform)
├── agentd/                           # Remote daemon (Linux only)
├── gui/                              # Tauri v2 + React + xterm.js
├── skills/termbridge/SKILL.md        # Agent Skill (also embedded in binary & MCP resource)
├── packaging/npm-platform/           # npm meta + platform package builder
├── scripts/                          # Node-free one-line installers (install.sh / install.ps1)
├── server.json                       # Official MCP Registry manifest
├── examples/mcp/                     # MCP config templates
└── docs/adr/                         # Architecture decision records (ADR-0001 ~ ADR-0020)
```

## Roadmap

| Phase | Topic | Status |
|---|---|---|
| Phase 0 | Prototype validation (MCP / SSH PTY / ssh config) | ✅ Complete |
| Phase 1 | Interactive Session (SSH + PTY + SFTP basics) | ✅ Complete |
| Phase 2 | SFTP extensions (mkdir / list / remove / chmod) | ✅ Complete |
| Phase 3 | Remote Persistent Runtime (daemon + detach/attach) | ✅ Complete |
| Phase 4 | Observability (Timeline) | ✅ Complete |
| Phase 5 | Remote Workspace (SFTP dir recursive + env detection) | ✅ Complete |
| Phase 6 | Execution State + Reconnect + Agent Terminal Protocol | ✅ Complete |
| Phase 7 | CLI + Cross-platform + GUI + Provider API Freeze | ✅ Complete |
| Phase 8 | Adoption / Bootstrap (Skill + out-of-box + Dogfooding) | ✅ Complete |
| [ADR-0016](docs/adr/0016-runtime-freeze.md) | **Runtime Freeze** | ✅ Frozen |
| Future | Local / Docker / WSL Provider, Playbook, advanced GUI | Planned |

> **Boundary Statement** (ADR-0008): TermBridge is a Remote Terminal Runtime, not an AI Ops Platform. It does not handle config validation / playbook / service orchestration / desired state. Orchestration layer is a separate future project.

## Verification Matrix

| Test Suite | Result |
|---|---|
| P0 execution semantics (ADR-0012) | 33/33 ✅ |
| T17 attach/cursor boundary | 8/8 ✅ |
| Cross-restart E2E | 5/5 ✅ |
| T16 resize | 6/6 ✅ |
| Unit tests (`termbridge` + `agentd` + `auth-helper`) | 516/516 ✅ |

## License

[MIT](LICENSE)
