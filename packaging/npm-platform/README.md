# @summerxzp/termbridge-mcp

**TermBridge** — Persistent, recoverable SSH & SFTP remote terminal runtime (MCP server + CLI) for AI coding agents.

- **SSH-first & secure**: uses your `~/.ssh/config`, SSH Agent / `IdentityFile`, strict `known_hosts` checking, and out-of-band native credential dialogs (`bootstrap_host` never puts passwords in LLM context).
- **Real PTY terminal semantics**: byte stream + monotonic cursor + `wait_for` + `strip_ansi` + interactive TUI support.
- **SFTP & Persistent daemon**: atomic file/directory transfers + optional remote `termbridge-agentd` (Linux `x86_64` & `aarch64`) that survives MCP restarts.
- **Built-in Agent Skill & Diagnostics**: `termbridge skill install` syncs `SKILL.md` in one command, and `termbridge-mcp` also exposes it via MCP resource `termbridge://skill`.

---

## Quick Start

### Option A: Global Install (Recommended for Daily Use)

Installs both `termbridge-mcp` (MCP server) and `termbridge` (CLI for `doctor`, `skill install`, `session approve`) into your `PATH`. Fast startup, works offline.

```bash
npm install -g @summerxzp/termbridge-mcp
termbridge doctor          # verify SSH, auth helper, agentd, config
termbridge skill install   # install/update SKILL.md for your AI client
```

Then configure your MCP client:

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

### Option B: Zero-Install via `npx`

One-line setup for popular AI coding clients:

```bash
# Claude Code
claude mcp add termbridge -- npx -y @summerxzp/termbridge-mcp@latest

# OpenAI Codex CLI
codex mcp add termbridge -- npx -y @summerxzp/termbridge-mcp@latest
```

Or add to your MCP config (Cursor / Trae / OpenCode / Claude Desktop):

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

> Using `npx` without global install? You can still run any CLI subcommand via:
> ```bash
> npx -y -p @summerxzp/termbridge-mcp termbridge doctor
> npx -y -p @summerxzp/termbridge-mcp termbridge skill install
> npx -y -p @summerxzp/termbridge-mcp termbridge session approve <session_id>
> ```

---

## Supported Platforms

Prebuilt native binaries are installed automatically via npm `optionalDependencies` (zero postinstall downloads):

| Platform | Package | Support Tier & Baseline |
|---|---|---|
| Windows x64 | `@summerxzp/termbridge-win32-x64` | **Primary** — Windows 10+ / Server 2016+ (static CRT) |
| Linux x64 | `@summerxzp/termbridge-linux-x64` | **Primary** — Any modern Linux distro (musl static, zero glibc deps) |
| macOS Apple Silicon | `@summerxzp/termbridge-darwin-arm64` | **CI-built / Community** — macOS 11+ (built & tested in CI; not tested on physical Mac hardware) |

Remote persistent daemon (`termbridge-agentd`) bundles **Linux `x86_64` and `aarch64`** static binaries (both built & unit-tested in CI); standard SSH sessions (`persistent=false`) work on any remote Linux/Unix host regardless of architecture.
Need a Node-free install? Download from [GitHub Releases](https://github.com/summerxzp/TermBridge/releases) or use the one-line installer in the [repository README](https://github.com/summerxzp/TermBridge#readme).

## Links

- Documentation & Architecture (ADRs): https://github.com/summerxzp/TermBridge#readme
- Getting Started Guide: https://github.com/summerxzp/TermBridge/blob/master/docs/getting-started.md
- Issues & Releases: https://github.com/summerxzp/TermBridge/releases
