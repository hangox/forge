#!/usr/bin/env node
/**
 * 多端 Agent 配置与 Skills 一致性守卫。
 *
 * 检查目标目录（默认当前工作目录，可用 `--root <dir>` 指定）下的三端配置：
 *   1. `AGENTS.md` 存在、非空且字节数 <= 24000（满足 Antigravity 24 KB 单文件上限与 Codex 32 KiB 上限）；
 *   2. `CLAUDE.md` 存在、为普通文件（非 symlink），且包含单独一行 `@AGENTS.md`；
 *   3. `.claude/skills` 与 `.agents/skills` 均为真实目录且条目集合（过滤 `.DS_Store`）1:1 完全一致；
 *   4. 所有 symlink 必须为相对路径且单跳直达实体目录（禁止绝对路径与二跳 symlink），两侧同名词条指向同一真实目录；
 *   5. 每个去重后的实体 `SKILL.md` 具备合法 YAML frontmatter，且 `name === <目录名>`、`description` 非空。
 */

import { execFileSync } from 'node:child_process';
import { lstatSync, readdirSync, readFileSync, readlinkSync, realpathSync } from 'node:fs';
import { isAbsolute, join, resolve } from 'node:path';

const MAX_AGENTS_MD_BYTES = 24_000;

interface ParsedSkillHeader {
  name?: unknown;
  description?: unknown;
}

/** 解析命令行参数，支持 `--root <dir>`。 */
function parseRootArg(argv: readonly string[]): string {
  let rootDir = process.cwd();
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--root') {
      const next = argv[i + 1];
      if (!next) {
        console.error('✕ 参数错误：--root 后面缺少目录路径');
        process.exit(2);
      }
      rootDir = next;
      i += 1;
    } else if (arg.startsWith('--root=')) {
      rootDir = arg.slice('--root='.length);
      if (!rootDir) {
        console.error('✕ 参数错误：--root= 后面缺少目录路径');
        process.exit(2);
      }
    } else if (arg === '-h' || arg === '--help') {
      console.log('用法：node scripts/check-agent-configs.ts [--root <目录>]');
      process.exit(0);
    } else {
      console.error(`✕ 未知参数：${arg}`);
      process.exit(2);
    }
  }
  return resolve(rootDir);
}

/** 从 SKILL.md 文本提取 YAML frontmatter 原文（位于首行 `---` 与配对结束行 `---` 之间）。 */
function extractFrontmatter(content: string): { ok: true; yamlText: string } | { ok: false; reason: string } {
  const normalized = content.startsWith('\uFEFF') ? content.slice(1) : content;
  const lines = normalized.split(/\r?\n/);
  if (lines.length === 0 || lines[0].trim() !== '---') {
    return { ok: false, reason: '文件首行不是 "---"' };
  }
  let endIndex = -1;
  for (let i = 1; i < lines.length; i += 1) {
    if (lines[i].trim() === '---') {
      endIndex = i;
      break;
    }
  }
  if (endIndex < 0) {
    return { ok: false, reason: '未找到成对的 frontmatter 结束行 "---"' };
  }
  return { ok: true, yamlText: lines.slice(1, endIndex).join('\n') };
}

/** 检查当前环境 python3 是否支持 PyYAML。 */
function hasPyYaml(): boolean {
  try {
    execFileSync('python3', ['-c', 'import yaml'], { stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
}

/** 批量调用 PyYAML 严格解析全部 SKILL.md 的 frontmatter。 */
function parseYamlWithPython(
  items: readonly { skillName: string; skillMdPath: string; yamlText: string }[],
): Map<string, { ok: true; data: ParsedSkillHeader } | { ok: false; reason: string }> {
  const pyScript = [
    'import json, sys, yaml',
    'items = json.load(sys.stdin)',
    'out = {}',
    'for item in items:',
    '    key = item["skillName"]',
    '    try:',
    '        parsed = yaml.safe_load(item["yamlText"])',
    '        if not isinstance(parsed, dict):',
    '            out[key] = {"ok": False, "reason": "YAML frontmatter 顶层不是映射对象"}',
    '        else:',
    '            out[key] = {"ok": True, "data": parsed}',
    '    except Exception as exc:',
    '        out[key] = {"ok": False, "reason": f"YAML 解析失败: {exc}"}',
    'print(json.dumps(out, ensure_ascii=False))',
  ].join('\n');

  const stdout = execFileSync('python3', ['-c', pyScript], {
    input: JSON.stringify(items),
    encoding: 'utf8',
    maxBuffer: 4 * 1024 * 1024,
  });
  const parsed = JSON.parse(stdout) as Record<
    string,
    { ok: true; data: ParsedSkillHeader } | { ok: false; reason: string }
  >;
  return new Map(Object.entries(parsed));
}

/**
 * 兜底 YAML frontmatter 解析器（仅在环境无 PyYAML 时启用）。
 * 支持常见键值对、单/双引号标量与 `>` / `>-` / `|` / `|-` 折叠或保留块标量，并拒绝 Tab 缩进。
 */
function parseYamlFallback(yamlText: string): { ok: true; data: ParsedSkillHeader } | { ok: false; reason: string } {
  const lines = yamlText.split(/\r?\n/);
  const result: Record<string, string> = {};
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    if (line.trim() === '' || line.trim().startsWith('#')) {
      i += 1;
      continue;
    }
    if (line.startsWith('\t') || line.startsWith(' ')) {
      return { ok: false, reason: `第 ${i + 1} 行出现未预期的缩进` };
    }
    const match = line.match(/^([A-Za-z0-9_-]+)\s*:\s*(.*)$/);
    if (!match) {
      return { ok: false, reason: `第 ${i + 1} 行不是合法的 YAML 键值对: ${line}` };
    }
    const key = match[1];
    const rest = match[2];

    if (rest === '>' || rest === '>-' || rest === '|' || rest === '|-') {
      const blockLines: string[] = [];
      let blockIndent: number | null = null;
      i += 1;
      while (i < lines.length) {
        const nextLine = lines[i];
        if (nextLine.trim() === '') {
          blockLines.push('');
          i += 1;
          continue;
        }
        if (nextLine.startsWith('\t')) {
          return { ok: false, reason: `第 ${i + 1} 行缩进包含 Tab` };
        }
        const indentMatch = nextLine.match(/^( +)/);
        if (!indentMatch) {
          break;
        }
        const indent = indentMatch[1].length;
        if (blockIndent === null) {
          blockIndent = indent;
        } else if (indent < blockIndent) {
          return { ok: false, reason: `第 ${i + 1} 行块标量缩进不一致` };
        }
        blockLines.push(nextLine.slice(blockIndent));
        i += 1;
      }
      const joined = rest.startsWith('>') ? blockLines.join(' ').trim() : blockLines.join('\n').trim();
      result[key] = joined;
      continue;
    }

    let val = rest.trim();
    if ((val.startsWith('"') && val.endsWith('"') && val.length >= 2) ||
        (val.startsWith("'") && val.endsWith("'") && val.length >= 2)) {
      val = val.slice(1, -1);
    } else if (val.startsWith('"') || val.startsWith("'")) {
      return { ok: false, reason: `第 ${i + 1} 行存在未闭合引号` };
    }
    result[key] = val;
    i += 1;
  }

  return { ok: true, data: result };
}

/** 列出 skills 目录下的条目（过滤 `.DS_Store`，按名称排序）。 */
function listSkillEntries(dirPath: string): string[] {
  return readdirSync(dirPath)
    .filter((name) => name !== '.DS_Store')
    .sort();
}

/** 校验单个 skill 目录或其单跳相对软链，返回解析后的真实目录路径。 */
function validateSkillEntry(
  skillsDir: string,
  dirLabel: string,
  name: string,
  problems: string[],
): string | null {
  const entryPath = join(skillsDir, name);
  let st;
  try {
    st = lstatSync(entryPath);
  } catch (err) {
    problems.push(`✕ ${dirLabel}/${name} 读取状态失败: ${(err as Error).message}`);
    return null;
  }

  if (st.isSymbolicLink()) {
    const linkTarget = readlinkSync(entryPath);
    if (isAbsolute(linkTarget)) {
      problems.push(`✕ ${dirLabel}/${name} 使用了绝对路径软链 (${linkTarget})，必须为相对路径`);
      return null;
    }
    const directTarget = resolve(skillsDir, linkTarget);
    let targetStat;
    try {
      targetStat = lstatSync(directTarget);
    } catch {
      problems.push(`✕ ${dirLabel}/${name} 软链断裂 -> ${linkTarget}`);
      return null;
    }
    if (targetStat.isSymbolicLink()) {
      problems.push(`✕ ${dirLabel}/${name} 存在多跳软链 (${linkTarget} -> 另一个 symlink)，必须单跳直达实体目录`);
      return null;
    }
    if (!targetStat.isDirectory()) {
      problems.push(`✕ ${dirLabel}/${name} 软链目标不是目录: ${linkTarget}`);
      return null;
    }
  } else if (!st.isDirectory()) {
    problems.push(`✕ ${dirLabel}/${name} 既不是目录也不是软链`);
    return null;
  }

  try {
    const real = realpathSync(entryPath);
    const skillMd = join(real, 'SKILL.md');
    const skillMdStat = lstatSync(skillMd);
    if (!skillMdStat.isFile()) {
      problems.push(`✕ ${dirLabel}/${name} 对应的 SKILL.md 不是普通文件: ${skillMd}`);
      return null;
    }
    return real;
  } catch (err) {
    problems.push(`✕ ${dirLabel}/${name} 无法定位有效实体或 SKILL.md: ${(err as Error).message}`);
    return null;
  }
}

function main(): void {
  const root = parseRootArg(process.argv.slice(2));
  const problems: string[] = [];

  const agentsMdPath = join(root, 'AGENTS.md');
  const claudeMdPath = join(root, 'CLAUDE.md');
  const claudeSkillsDir = join(root, '.claude', 'skills');
  const agentsSkillsDir = join(root, '.agents', 'skills');

  console.log(`检查根目录：${root}`);

  // 1. 校验 AGENTS.md
  let agentsBytes = -1;
  try {
    const st = lstatSync(agentsMdPath);
    if (!st.isFile()) {
      problems.push('✕ AGENTS.md 不是普通文件（不可为 symlink 或目录）');
    } else {
      const content = readFileSync(agentsMdPath, 'utf8');
      agentsBytes = Buffer.byteLength(content, 'utf8');
      if (agentsBytes === 0 || content.trim().length === 0) {
        problems.push('✕ AGENTS.md 内容为空');
      } else if (agentsBytes > MAX_AGENTS_MD_BYTES) {
        problems.push(
          `✕ AGENTS.md 体积为 ${agentsBytes} 字节，超过 Antigravity 单文件上限 ${MAX_AGENTS_MD_BYTES} 字节`,
        );
      }
    }
  } catch (err) {
    problems.push(`✕ 缺少或无法读取 AGENTS.md: ${(err as Error).message}`);
  }
  console.log(`AGENTS.md 体积：${agentsBytes >= 0 ? `${agentsBytes} 字节（上限 ${MAX_AGENTS_MD_BYTES}）` : '读取失败'}`);

  // 2. 校验 CLAUDE.md
  let claudeShellOk = false;
  try {
    const st = lstatSync(claudeMdPath);
    if (st.isSymbolicLink()) {
      problems.push('✕ CLAUDE.md 是符号链接，必须保持普通文件并使用 @AGENTS.md 语法引入');
    } else if (!st.isFile()) {
      problems.push('✕ CLAUDE.md 不是普通文件');
    } else {
      const lines = readFileSync(claudeMdPath, 'utf8').split(/\r?\n/);
      const hasImportLine = lines.some((l) => l.trim() === '@AGENTS.md');
      if (!hasImportLine) {
        problems.push('✕ CLAUDE.md 缺少单独一行的 @AGENTS.md 引入指令');
      } else {
        claudeShellOk = true;
      }
    }
  } catch (err) {
    problems.push(`✕ 缺少或无法读取 CLAUDE.md: ${(err as Error).message}`);
  }
  console.log(`CLAUDE.md 入口壳：${claudeShellOk ? '普通文件且含 @AGENTS.md' : '校验未通过'}`);

  // 3. 校验 .claude/skills 与 .agents/skills 目录本身
  let claudeDirOk = false;
  let agentsDirOk = false;
  try {
    const st = lstatSync(claudeSkillsDir);
    if (st.isDirectory() && !st.isSymbolicLink()) {
      claudeDirOk = true;
    } else {
      problems.push('✕ .claude/skills 必须是真实目录（不可为 symlink）');
    }
  } catch (err) {
    problems.push(`✕ 缺少 .claude/skills 目录: ${(err as Error).message}`);
  }
  try {
    const st = lstatSync(agentsSkillsDir);
    if (st.isDirectory() && !st.isSymbolicLink()) {
      agentsDirOk = true;
    } else {
      problems.push('✕ .agents/skills 必须是真实目录（不可为 symlink）');
    }
  } catch (err) {
    problems.push(`✕ 缺少 .agents/skills 目录: ${(err as Error).message}`);
  }

  let claudeEntries: string[] = [];
  let agentsEntries: string[] = [];
  if (claudeDirOk) claudeEntries = listSkillEntries(claudeSkillsDir);
  if (agentsDirOk) agentsEntries = listSkillEntries(agentsSkillsDir);

  console.log(`.claude/skills (${claudeEntries.length})：${claudeEntries.join(', ') || '（空）'}`);
  console.log(`.agents/skills (${agentsEntries.length})：${agentsEntries.join(', ') || '（空）'}`);

  if (claudeDirOk && agentsDirOk) {
    if (claudeEntries.length === 0) {
      problems.push('✕ .claude/skills 与 .agents/skills 为空，探针覆盖异常');
    }
    const onlyInClaude = claudeEntries.filter((n) => !agentsEntries.includes(n));
    const onlyInAgents = agentsEntries.filter((n) => !claudeEntries.includes(n));
    if (onlyInClaude.length > 0) {
      problems.push(`✕ .claude/skills 多出未映射到 .agents/skills 的条目: ${onlyInClaude.join(', ')}`);
    }
    if (onlyInAgents.length > 0) {
      problems.push(`✕ .agents/skills 多出未存在于 .claude/skills 的条目: ${onlyInAgents.join(', ')}`);
    }

    // 4. 逐项验证软链与真实实体路径一致性
    const common = claudeEntries.filter((n) => agentsEntries.includes(n));
    const resolvedSkillDirs = new Map<string, string>();
    for (const name of common) {
      const realClaude = validateSkillEntry(claudeSkillsDir, '.claude/skills', name, problems);
      const realAgents = validateSkillEntry(agentsSkillsDir, '.agents/skills', name, problems);
      if (realClaude && realAgents) {
        if (realClaude !== realAgents) {
          problems.push(
            `✕ ${name} 在两侧指向不同的实体目录：.claude/skills -> ${realClaude}，.agents/skills -> ${realAgents}`,
          );
        } else {
          resolvedSkillDirs.set(name, realClaude);
        }
      }
    }

    // 5. 对去重后的实体 SKILL.md 做严格 YAML frontmatter 校验
    const yamlItems: { skillName: string; skillMdPath: string; yamlText: string }[] = [];
    for (const [skillName, dirPath] of resolvedSkillDirs) {
      const skillMdPath = join(dirPath, 'SKILL.md');
      const raw = readFileSync(skillMdPath, 'utf8');
      const extracted = extractFrontmatter(raw);
      if (!extracted.ok) {
        problems.push(`✕ ${skillName}/SKILL.md frontmatter 提取失败: ${extracted.reason}`);
      } else {
        yamlItems.push({ skillName, skillMdPath, yamlText: extracted.yamlText });
      }
    }

    if (yamlItems.length > 0) {
      const usePyYaml = hasPyYaml();
      console.log(`YAML 校验器口径：${usePyYaml ? 'PyYAML (yaml.safe_load)' : '内置严格解析器（环境无 PyYAML）'}`);
      const parsedMap = usePyYaml
        ? parseYamlWithPython(yamlItems)
        : new Map(yamlItems.map((it) => [it.skillName, parseYamlFallback(it.yamlText)]));

      for (const item of yamlItems) {
        const res = parsedMap.get(item.skillName);
        if (!res) {
          problems.push(`✕ ${item.skillName}/SKILL.md 未返回 YAML 解析结果`);
          continue;
        }
        if (!res.ok) {
          problems.push(`✕ ${item.skillName}/SKILL.md ${res.reason}`);
          continue;
        }
        const nameVal = res.data.name;
        const descVal = res.data.description;
        if (typeof nameVal !== 'string' || nameVal.trim() === '') {
          problems.push(`✕ ${item.skillName}/SKILL.md frontmatter 缺少非空字符串 name`);
        } else if (nameVal !== item.skillName) {
          problems.push(`✕ ${item.skillName}/SKILL.md frontmatter name="${nameVal}" 与目录名 "${item.skillName}" 不一致`);
        }
        if (typeof descVal !== 'string' || descVal.trim() === '') {
          problems.push(`✕ ${item.skillName}/SKILL.md frontmatter 缺少非空字符串 description`);
        }
      }
    }
  }

  console.log('');
  if (problems.length > 0) {
    for (const p of problems) {
      console.error(p);
    }
    console.error(`\n✕ 校验失败：共 ${problems.length} 项问题`);
    process.exit(1);
  }
  console.log(`✓ 通过：AGENTS.md、CLAUDE.md 入口壳与 ${claudeEntries.length} 个双目录 Skill 全部一致且合法`);
}

main();
