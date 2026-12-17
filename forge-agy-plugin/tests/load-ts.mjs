import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { build } from 'esbuild';

export async function loadTsModule(url) {
  const dir = mkdtempSync(resolve(tmpdir(), 'forge-agy-ts-'));
  const outFile = resolve(dir, 'mod.mjs');
  try {
    await build({
      entryPoints: [decodeURIComponent(url.pathname)],
      outfile: outFile,
      bundle: true,
      format: 'esm',
      platform: 'node',
      target: 'node20',
      logLevel: 'silent',
    });
    return await import(pathToFileURL(outFile).href);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
