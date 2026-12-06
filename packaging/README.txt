TermBridge
==========

Remote Terminal Runtime for AI Agents.

Quick Start
-----------

1. Keep termbridge-mcp, termbridge, termbridge-auth-helper, and resources/ in the same directory.
2. Run `termbridge doctor` to verify SSH, helper, agentd, and config.
3. Run `termbridge skill install` to install/sync SKILL.md into your AI client's skill directory.
4. Import mcp-config.json into your MCP client (TraeCode / Claude Code / Codex / OpenCode / Cursor) and adjust "command" if not on PATH.
5. Restart your MCP client.

Files
-----

termbridge-mcp            MCP server binary (main entry point)
termbridge                CLI binary (human admin tool, optional)
termbridge-auth-helper    Credential helper (must be in same directory as termbridge-mcp)
mcp-config.json           MCP server configuration template
SKILL.md                  Agent Terminal Protocol operational guide
resources/agentd/         Remote daemon binaries for Linux x86_64 & aarch64
                          (auto-deployed to target host by open_session(persistent=true),
                          do not run locally)

Upgrading
---------

1. Replace the files in this directory (or run `npm install -g @summerxzp/termbridge-mcp@latest`).
2. Run `termbridge skill install` to update the SKILL.md copy in your AI client(s).
3. Restart your MCP client. Existing persistent sessions are unaffected.

First Connection
----------------

Use the bootstrap_host MCP tool for first-time SSH key deployment.
Password is prompted via native OS dialog (never enters LLM context).

Documentation
-------------

Full docs: https://github.com/summerxzp/TermBridge#readme
Getting started: docs/getting-started.md
Architecture decisions: docs/adr/

License
-------

MIT
