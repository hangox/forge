#!/usr/bin/env node
import { cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { build } from 'esbuild';

// 说明：所有仓库内路径使用 `new URL('<rel>', import.meta.url)`，避免触发 scripts/ci 守卫盲区。
const APP_HTML_TPL = new URL('../src/app/index.html', import.meta.url);
const APP_CSS = new URL('../src/app/styles.css', import.meta.url);
const APP_ENTRY = new URL('../src/app/app.ts', import.meta.url);
const SERVER_ENTRY = new URL('../src/mcp-server.ts', import.meta.url);
const SIDECAR_ENTRY = new URL('../src/sidecar/sidecar-server.ts', import.meta.url);
const OUT_HTML = new URL('../plugin/dist/progress.html', import.meta.url);
const OUT_SERVER = new URL('../plugin/dist/mcp-server.mjs', import.meta.url);
const OUT_SIDECAR = new URL('../plugin/sidecars/forge_ui/dist/server.mjs', import.meta.url);
const PLUGIN_ROOT = new URL('../plugin', import.meta.url);
const SHARED_SKILLS = new URL('../../forge-cc-plugin/skills', import.meta.url);

function parseStageArg(argv) {
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--stage') {
      const next = argv[i + 1];
      if (!next) throw new Error('--stage 缺少目标目录参数');
      return resolve(next);
    }
    if (arg && arg.startsWith('--stage=')) {
      const val = arg.slice('--stage='.length);
      if (!val) throw new Error('--stage= 缺少目标目录参数');
      return resolve(val);
    }
  }
  return null;
}

function writeIfChanged(url, content) {
  let prev = null;
  try {
    prev = readFileSync(url, 'utf8');
  } catch {
    prev = null;
  }
  if (prev !== content) {
    writeFileSync(url, content, 'utf8');
  }
}

async function main() {
  mkdirSync(new URL('../plugin/dist', import.meta.url), { recursive: true });

  // 1. 打包单文件前端 MCP App（零外链，适应默认 default-src 'none' CSP）
  const appResult = await build({
    entryPoints: [decodeURIComponent(APP_ENTRY.pathname)],
    bundle: true,
    write: false,
    format: 'iife',
    platform: 'browser',
    target: ['es2022', 'chrome120'],
    minify: true,
    legalComments: 'none',
    logLevel: 'silent',
  });

  const bundledJs = appResult.outputFiles[0]?.text ?? '';
  if (!bundledJs) {
    throw new Error('esbuild 未生成前端 app bundle');
  }

  const cssText = readFileSync(APP_CSS, 'utf8').trim();
  const tplText = readFileSync(APP_HTML_TPL, 'utf8');

  // 使用函数替换防止 JS/CSS 内容中的 `$&` / `$'` 等替换模式被解释
  // 防止内联脚本中意外出现 `</script>` 字面量提前闭合 HTML 标签
  const safeJs = bundledJs.replace(/<\/script/gi, '<\\/script');
  const htmlOut = tplText
    .replace('/* <!--FORGE_APP_STYLE--> */', () => cssText)
    .replace('/* <!--FORGE_APP_SCRIPT--> */', () => safeJs);

  writeIfChanged(OUT_HTML, htmlOut);

  // 2. 打包零运行时依赖的单文件 stdio MCP Server
  const serverResult = await build({
    entryPoints: [decodeURIComponent(SERVER_ENTRY.pathname)],
    bundle: true,
    write: false,
    format: 'esm',
    platform: 'node',
    target: 'node20',
    loader: { '.html': 'text' },
    banner: {
      js: [
        "import { createRequire as __forgeCreateRequire } from 'node:module';",
        'const require = __forgeCreateRequire(import.meta.url);',
      ].join('\n'),
    },
    minify: true,
    legalComments: 'none',
    logLevel: 'silent',
  });

  const serverCode = serverResult.outputFiles[0]?.text ?? '';
  if (!serverCode) {
    throw new Error('esbuild 未生成 mcp-server bundle');
  }

  writeIfChanged(OUT_SERVER, serverCode);

  // 3. 打包零运行时依赖的 Forge UI Sidecar 反向代理服务
  mkdirSync(new URL('../plugin/sidecars/forge_ui/dist', import.meta.url), { recursive: true });
  const sidecarResult = await build({
    entryPoints: [decodeURIComponent(SIDECAR_ENTRY.pathname)],
    bundle: true,
    write: false,
    format: 'esm',
    platform: 'node',
    target: 'node20',
    minify: true,
    legalComments: 'none',
    logLevel: 'silent',
  });

  const sidecarCode = sidecarResult.outputFiles[0]?.text ?? '';
  if (!sidecarCode) {
    throw new Error('esbuild 未生成 sidecar server bundle');
  }

  writeIfChanged(OUT_SIDECAR, sidecarCode);

  const stageDir = parseStageArg(process.argv.slice(2));
  if (stageDir) {
    rmSync(stageDir, { recursive: true, force: true });
    mkdirSync(stageDir, { recursive: true });
    cpSync(decodeURIComponent(PLUGIN_ROOT.pathname), stageDir, { recursive: true });
    cpSync(decodeURIComponent(SHARED_SKILLS.pathname), resolve(stageDir, 'skills'), {
      recursive: true,
    });
  }
}

main().catch((err) => {
  process.stderr.write(`[build] 失败: ${err instanceof Error ? err.stack ?? err.message : String(err)}\n`);
  process.exit(1);
});
