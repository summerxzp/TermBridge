// build-platform-packages.mjs
//
// 从 release staging 目录生成各平台子包（@summerxzp/termbridge-<os>-<arch>）并同步主包版本。
// 每个平台包内是「完整 release 目录」（trio 二进制 + resources/agentd + SKILL.md + 配置），
// 保证 exe 同目录布局与 Rust 侧 current_exe()/相对路径语义。
//
// 用法：
//   node scripts/build-platform-packages.mjs \
//     --version 0.3.4 \
//     --os-arch win32-x64 --staging ./staging/win32-x64 \
//     --os-arch linux-x64 --staging ./staging/linux-x64 \
//     --os-arch darwin-arm64 --staging ./staging/darwin-arm64 \
//     [--main ../package.json] [--out ./generated]

import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_MAIN = path.resolve(HERE, '..', 'package.json');
const DEFAULT_OUT = path.resolve(HERE, '..', 'generated');

const SCOPE = '@summerxzp';
const REPO_URL = 'git+https://github.com/summerxzp/TermBridge.git';
const HOMEPAGE = 'https://github.com/summerxzp/TermBridge#readme';
const BUGS_URL = 'https://github.com/summerxzp/TermBridge/issues';

const PLATFORM_META = {
  'win32-x64': { os: ['win32'], cpu: ['x64'] },
  'linux-x64': { os: ['linux'], cpu: ['x64'] },
  'darwin-arm64': { os: ['darwin'], cpu: ['arm64'] },
};

function parseArgs(argv) {
  const out = { platforms: [], version: undefined, main: DEFAULT_MAIN, outDir: DEFAULT_OUT };
  let pendingKey = null;
  for (let i = 2; i < argv.length; i += 2) {
    const k = argv[i];
    const v = argv[i + 1];
    if (k === '--version') out.version = v;
    else if (k === '--main') out.main = path.resolve(v);
    else if (k === '--out') out.outDir = path.resolve(v);
    else if (k === '--os-arch') pendingKey = v;
    else if (k === '--staging') {
      if (!pendingKey) {
        console.error('--staging 前必须指定 --os-arch <key>');
        process.exit(2);
      }
      out.platforms.push({ key: pendingKey, staging: path.resolve(v) });
      pendingKey = null;
    }
  }
  return out;
}

const args = parseArgs(process.argv);
if (!args.version || args.platforms.length === 0) {
  console.error('用法：--version X.Y.Z --os-arch <key> --staging <dir> [更多平台] [--main] [--out]');
  process.exit(2);
}

// 1) 生成平台包
for (const { key, staging } of args.platforms) {
  const meta = PLATFORM_META[key];
  if (!meta) {
    console.error(`未知平台 key：${key}（支持 ${Object.keys(PLATFORM_META).join(' / ')}）`);
    process.exit(2);
  }
  if (!existsSync(staging)) {
    console.error(`staging 目录不存在：${staging}`);
    process.exit(2);
  }
  const destDir = path.join(args.outDir, `termbridge-${key}`);
  rmSync(destDir, { recursive: true, force: true });
  cpSync(staging, destDir, { recursive: true });

  // bin 字段说明：
  // - Unix 平台包保留 trio 的 bin 条目，确保 npm pack 对三个二进制均保留 0755 可执行位
  //   （npm 只会把顶层主包的 bin 链入全局 PATH，平台子包作为 optionalDependency 不会污染用户 PATH）。
  // - Windows 平台包仅对用户入口 termbridge / termbridge-mcp 生成无扩展名 shim（npm 禁止 bin 值含 .exe）；
  //   termbridge-auth-helper.exe 由 termbridge-mcp.exe 同目录直接启动，Windows 无需可执行位或 shim。
  const UNIX_BINS = ['termbridge', 'termbridge-mcp', 'termbridge-auth-helper'];
  const WIN_BINS = ['termbridge', 'termbridge-mcp'];
  const isWin = key.startsWith('win32-');
  const binEntries = {};

  if (!isWin) {
    for (const cmd of UNIX_BINS) {
      if (existsSync(path.join(destDir, cmd))) {
        binEntries[cmd] = `./${cmd}`;
      }
    }
  } else {
    for (const cmd of WIN_BINS) {
      if (existsSync(path.join(destDir, `${cmd}.exe`))) {
        const shim = `#!/usr/bin/env node\n// Windows shim for ${cmd}.exe\nconst { spawn } = require('child_process');\nconst path = require('path');\nconst exe = path.join(__dirname, '${cmd}.exe');\nconst child = spawn(exe, process.argv.slice(2), { stdio: 'inherit', env: { ...process.env, TERMBRIDGE_INSTALL_METHOD: 'npm' } });\nprocess.on('SIGINT', () => { ${cmd === 'termbridge' ? '' : "try { child.kill('SIGINT'); } catch (_) {}"} });\nprocess.on('SIGTERM', () => { try { child.kill('SIGTERM'); } catch (_) {} });\nchild.on('error', (e) => { console.error('${cmd}.exe failed to start:', e.message); process.exit(1); });\nchild.on('exit', (code) => { process.exit(code === null ? 1 : code); });\n`;
        writeFileSync(path.join(destDir, cmd), shim);
        binEntries[cmd] = `./${cmd}`;
      }
    }
  }

  if (Object.keys(binEntries).length === 0) {
    console.error(`staging 目录中未找到任何入口二进制：${staging}`);
    process.exit(2);
  }

  const pkgName = `${SCOPE}/termbridge-${key}`;
  const platformReadme = `# ${pkgName}\n\nPlatform-specific binary package for [\`@summerxzp/termbridge-mcp\`](https://www.npmjs.com/package/@summerxzp/termbridge-mcp) (${key}).\n\nDo not install this package directly — install the main package instead:\n\n\`\`\`bash\nnpm install -g @summerxzp/termbridge-mcp\n# or\nnpx -y @summerxzp/termbridge-mcp@latest\n\`\`\`\n\nDocumentation: ${HOMEPAGE}\n`;
  writeFileSync(path.join(destDir, 'README.md'), platformReadme);

  const pkg = {
    name: pkgName,
    version: args.version,
    description: `TermBridge native runtime binaries for ${key} (internal platform package for @summerxzp/termbridge-mcp)`,
    license: 'MIT',
    homepage: HOMEPAGE,
    bugs: { url: BUGS_URL },
    repository: { type: 'git', url: REPO_URL },
    os: meta.os,
    cpu: meta.cpu,
    engines: { node: '>=18' },
    bin: binEntries,
    files: [
      'termbridge*',
      'resources/**',
      'SKILL.md',
      'mcp-config.json',
      'README.txt',
      'README.md',
    ],
    publishConfig: { access: 'public' },
  };
  writeFileSync(path.join(destDir, 'package.json'), JSON.stringify(pkg, null, 2) + '\n');
  console.log(`✓ 平台包 ${pkg.name}@${args.version}  →  ${destDir}`);
}

// 2) 同步主包版本与 optionalDependencies
const mainPkgPath = args.main;
const mainPkg = JSON.parse(readFileSync(mainPkgPath, 'utf8'));
mainPkg.version = args.version;
mainPkg.optionalDependencies = mainPkg.optionalDependencies || {};
for (const { key } of args.platforms) {
  mainPkg.optionalDependencies[`${SCOPE}/termbridge-${key}`] = args.version;
}
writeFileSync(mainPkgPath, JSON.stringify(mainPkg, null, 2) + '\n');
console.log(`✓ 主包 ${mainPkg.name}@${args.version}  版本与 optionalDependencies 已同步`);
mkdirSync(args.outDir, { recursive: true });
