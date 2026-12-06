'use strict';
// Thin launcher for @summerxzp/termbridge-mcp:
//   1. Resolves the platform package (@summerxzp/termbridge-<os>-<arch>) installed
//      via npm optionalDependencies (full release layout: binaries + resources/agentd + SKILL.md).
//   2. Spawns the native binary directly with zero downloads and inherits cwd so
//      local path_policy semantics stay intact (Rust resolves siblings via current_exe()).
const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');

const PLATFORMS = {
  'win32-x64': { pkg: '@summerxzp/termbridge-win32-x64', exe: true },
  'linux-x64': { pkg: '@summerxzp/termbridge-linux-x64', exe: false },
  'darwin-arm64': { pkg: '@summerxzp/termbridge-darwin-arm64', exe: false },
};
const BIN_NAMES = {
  termbridge: 'termbridge',
  'termbridge-mcp': 'termbridge-mcp',
};

function ensureExecutable(filePath) {
  try {
    const mode = fs.statSync(filePath).mode;
    if ((mode & 0o111) === 0) {
      fs.chmodSync(filePath, 0o755);
    }
  } catch (_) {}
}

function main(name) {
  const key = `${process.platform}-${process.arch}`;
  const meta = PLATFORMS[key];
  let bin;
  let pkgDir;
  try {
    if (!meta) {
      throw new Error(
        `Unsupported platform: ${process.platform}/${process.arch} ` +
          `(prebuilt matrix: win32-x64, linux-x64, darwin-arm64; other platforms can build from source)`,
      );
    }
    const base = BIN_NAMES[name];
    if (!base) throw new Error(`Unknown binary: ${name}`);
    pkgDir = path.dirname(require.resolve(`${meta.pkg}/package.json`));
    bin = path.join(pkgDir, meta.exe ? `${base}.exe` : base);
    if (!fs.existsSync(bin)) throw new Error(`Binary not found: ${bin}`);
    if (!meta.exe) {
      ensureExecutable(bin);
      const helper = path.join(pkgDir, 'termbridge-auth-helper');
      if (fs.existsSync(helper)) ensureExecutable(helper);
    }
  } catch (e) {
    console.error(
      `\nTermBridge failed to start: ${e.message}\n` +
        `If you installed with --no-optional / --omit=optional, platform package ${meta ? meta.pkg : ''} will be missing.\n` +
        `Recommended install: npm install -g @summerxzp/termbridge-mcp\n` +
        `Zero-install run:    npx -y @summerxzp/termbridge-mcp@latest\n` +
        `GitHub Releases:     https://github.com/summerxzp/TermBridge/releases\n`,
    );
    process.exitCode = 1;
    return;
  }

  // Async spawn + signal forwarding:
  // - `termbridge` CLI runs interactive raw-mode PTY: ignore SIGINT in Node so Ctrl+C reaches remote PTY cleanly.
  // - `termbridge-mcp` forwards SIGTERM/SIGINT/SIGHUP so Rust can cleanly detach/close SSH sessions & Control IPC.
  const child = spawn(bin, process.argv.slice(2), {
    stdio: 'inherit',
    env: {
      ...process.env,
      TERMBRIDGE_INSTALL_METHOD: 'npm',
    },
  });
  const isInteractiveCli = name === 'termbridge';
  const forward = (sig) => {
    try {
      child.kill(sig);
    } catch (_) {}
  };

  if (isInteractiveCli) {
    process.on('SIGINT', () => {});
  } else {
    process.on('SIGINT', () => forward('SIGINT'));
  }
  process.on('SIGTERM', () => forward('SIGTERM'));
  process.on('SIGHUP', () => forward('SIGHUP'));

  child.on('error', (e) => {
    console.error(`\nTermBridge failed to start: ${e.message}`);
    process.exit(1);
  });
  child.on('exit', (code, signal) => {
    if (signal) {
      try {
        process.kill(process.pid, signal);
      } catch (_) {
        process.exit(1);
      }
    } else {
      process.exit(code ?? 1);
    }
  });
}

module.exports = { main };
