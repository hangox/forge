import { existsSync, readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';

export interface ProjectDetectResult {
  project: string | null;
  configPath: string | null;
  error: string | null;
}

/**
 * 与 CLI（`crates/forge-client/src/config/global.rs::forge_home_from`）逐字对齐的 FORGE_HOME 判定。
 * 注意刻意不做 trim，空串视作未设置；非空直接返回去除末尾斜杠后的路径。
 */
export function resolveForgeHome(env: Record<string, string | undefined> = process.env): string | null {
  const override = env.FORGE_HOME;
  if (override != null && override !== '') {
    return override.replace(/[/\\]+$/, '');
  }
  const home = env.HOME;
  if (home != null && home !== '') {
    return `${home.replace(/[/\\]+$/, '')}/.forge`;
  }
  const userProfile = env.USERPROFILE;
  if (userProfile != null && userProfile !== '') {
    return `${userProfile.replace(/[/\\]+$/, '')}/.forge`;
  }
  return null;
}

/**
 * 从 `.forge/config.toml` 提取根级单行字符串键值（位于第一个 `[section]` 段头之前）。
 * 与 `forge-cc-plugin/hooks/register.tsx` 的 `rootTomlString` 保持相同校验语义。
 */
export function rootTomlString(text: string, key: string): string | null {
  const head = text.split(/^\s*\[/m, 1)[0] ?? '';
  const hit = new RegExp(`^[ \\t]*${key}[ \\t]*=[ \\t]*(.*)$`, 'm').exec(head);
  if (hit == null) return null;

  const raw = (hit[1] ?? '').trim();
  const quote = raw[0];
  if ((quote !== '"' && quote !== "'") || raw.startsWith(quote.repeat(3))) {
    throw new Error(`工程配置 ${key} 不是受支持的单行 TOML 字符串`);
  }

  const escapes: Record<string, string> = {
    b: '\b',
    t: '\t',
    n: '\n',
    f: '\f',
    r: '\r',
    '"': '"',
    '\\': '\\',
  };

  let value = '';
  for (let i = 1; i < raw.length; i++) {
    const ch = raw[i]!;
    if (ch === quote) {
      const tail = raw.slice(i + 1).trim();
      if (tail !== '' && !tail.startsWith('#')) {
        throw new Error(`工程配置 ${key} 字符串后有非法内容`);
      }
      if (value === '') {
        throw new Error(`工程配置 ${key} 不能为空`);
      }
      return value;
    }
    if (ch.charCodeAt(0) < 32 && ch !== '\t') {
      throw new Error(`工程配置 ${key} 含非法控制字符`);
    }
    if (quote === '"' && ch === '\\') {
      const escaped = raw[++i];
      if (escaped === 'u' || escaped === 'U') {
        const width = escaped === 'u' ? 4 : 8;
        const hex = raw.slice(i + 1, i + 1 + width);
        if (hex.length !== width || !/^[0-9a-fA-F]+$/.test(hex)) {
          throw new Error(`工程配置 ${key} 的 Unicode 转义无效`);
        }
        const scalar = Number.parseInt(hex, 16);
        if (scalar > 0x10ffff || (scalar >= 0xd800 && scalar <= 0xdfff)) {
          throw new Error(`工程配置 ${key} 的 Unicode 码点无效`);
        }
        value += String.fromCodePoint(scalar);
        i += width;
      } else {
        if (escaped == null || !Object.prototype.hasOwnProperty.call(escapes, escaped)) {
          throw new Error(`工程配置 ${key} 含未知转义`);
        }
        value += escapes[escaped];
      }
    } else {
      value += ch;
    }
  }

  throw new Error(`工程配置 ${key} 的字符串没有闭合`);
}

/**
 * 从指定工作目录向上查找 `.forge/config.toml`，提取根级 `name` 字段。
 */
export function detectProjectFromCwd(startCwd?: string): ProjectDetectResult {
  const baseDir = startCwd != null && startCwd.trim() !== '' ? startCwd.trim() : process.cwd();
  let current = resolve(baseDir);

  for (let depth = 0; depth < 64; depth++) {
    const candidate = resolve(current, '.forge', 'config.toml');
    if (existsSync(candidate)) {
      try {
        const content = readFileSync(candidate, 'utf8');
        const name = rootTomlString(content, 'name');
        return { project: name, configPath: candidate, error: null };
      } catch (err) {
        return {
          project: null,
          configPath: candidate,
          error: err instanceof Error ? err.message : String(err),
        };
      }
    }
    const parent = dirname(current);
    if (parent === current) break;
    current = parent;
  }

  return { project: null, configPath: null, error: null };
}
