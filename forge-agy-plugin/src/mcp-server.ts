import { readFileSync } from 'node:fs';
import {
  registerAppResource,
  registerAppTool,
  RESOURCE_MIME_TYPE,
} from '@modelcontextprotocol/ext-apps/server';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { z } from 'zod/v4';
import bundledAppHtml from '../plugin/dist/progress.html';
import { fetchJobDetailAndLogs, fetchProgressSnapshot, formatModelSummary } from './progress-client.ts';

const RESOURCE_URI = 'ui://forge/progress.html';

let lastCwd: string | undefined;

function loadAppHtml(): string {
  const overridePath = process.env.FORGE_AGY_APP_HTML;
  if (overridePath != null && overridePath.trim() !== '') {
    return readFileSync(overridePath.trim(), 'utf8');
  }
  return bundledAppHtml;
}

function resolveEffectiveCwd(cwd?: string): string | undefined {
  if (typeof cwd === 'string' && cwd.trim() !== '') {
    lastCwd = cwd.trim();
    return lastCwd;
  }
  if (lastCwd != null && lastCwd !== '') return lastCwd;
  const envWs = process.env.WORKSPACE_ROOT;
  if (typeof envWs === 'string' && envWs.trim() !== '') return envWs.trim();
  return undefined;
}

export function createForgeMcpServer(): McpServer {
  const server = new McpServer({
    name: 'forge-monitor',
    version: '0.1.0',
  });

  registerAppResource(
    server,
    'Forge 实时构建进度面板',
    RESOURCE_URI,
    {
      description: '展示本机 Forge 远程构建五段进度、同步统计、产物下载与日志尾部',
      _meta: {
        ui: {
          prefersBorder: false,
        },
      },
    },
    async () => ({
      contents: [
        {
          uri: RESOURCE_URI,
          mimeType: RESOURCE_MIME_TYPE,
          text: loadAppHtml(),
          _meta: {
            ui: {
              prefersBorder: false,
            },
          },
        },
      ],
    }),
  );

  // 模型与 entrypoint 入口：严格脱敏（不返回任何含 ui.token 的 URL）
  registerAppTool(
    server,
    'show_progress',
    {
      title: 'Forge Build',
      description:
        '打开或刷新 Forge 远程构建实时进度面板。调用 `forge run` 前调用一次（可传当前工作区路径 `cwd`），在 Antigravity 右侧面板实时展示构建阶段与日志。',
      inputSchema: {
        cwd: z
          .string()
          .optional()
          .describe('当前工程工作区目录，用于自动识别 `.forge/config.toml` 并置顶该工程构建'),
      },
      _meta: {
        ui: {
          resourceUri: RESOURCE_URI,
          visibility: ['model', 'app'],
        },
        'com.google.antigravity/ui': {
          entrypoints: [
            { type: 'aux_pane', title: 'Forge Build' },
            { type: 'global', title: 'Forge Build' },
          ],
        },
      },
    },
    async (args) => {
      const effectiveCwd = resolveEffectiveCwd(args?.cwd);
      const snap = await fetchProgressSnapshot({
        cwd: effectiveCwd,
        includeUrls: false,
      });
      const summary = formatModelSummary(snap);
      return {
        content: [{ type: 'text', text: summary }],
        structuredContent: {
          ...snap,
          activeCwd: effectiveCwd ?? null,
        } as unknown as Record<string, unknown>,
      };
    },
  );

  // 仅 App 可调用的轮询工具（模型不可见，可安全携带本机 forge_ui_token 跳转链接）
  registerAppTool(
    server,
    'poll_progress',
    {
      title: 'Poll Forge Progress',
      description: '仅供嵌入式进度 UI 内部轮询本机 forge daemon 进度快照',
      inputSchema: {
        cwd: z.string().optional(),
      },
      _meta: {
        ui: {
          visibility: ['app'],
        },
      },
    },
    async (args) => {
      const effectiveCwd = resolveEffectiveCwd(args?.cwd);
      const snap = await fetchProgressSnapshot({
        cwd: effectiveCwd,
        includeUrls: true,
      });
      return {
        content: [{ type: 'text', text: 'ok' }],
        structuredContent: {
          ...snap,
          activeCwd: effectiveCwd ?? null,
        } as unknown as Record<string, unknown>,
      };
    },
  );

  // 仅 App 可调用的构建详情与尾部日志查询工具
  registerAppTool(
    server,
    'get_job_detail',
    {
      title: 'Get Forge Job Detail',
      description: '仅供嵌入式进度 UI 查询指定构建的产物与尾部日志',
      inputSchema: {
        jobId: z.string().min(1).describe('构建任务 ID（meta/目录 ID）'),
      },
      _meta: {
        ui: {
          visibility: ['app'],
        },
      },
    },
    async (args) => {
      const detail = await fetchJobDetailAndLogs(args.jobId, { includeUrls: true });
      return {
        content: [{ type: 'text', text: detail.ok ? 'ok' : (detail.error ?? 'error') }],
        structuredContent: detail as unknown as Record<string, unknown>,
      };
    },
  );

  return server;
}

async function main(): Promise<void> {
  const server = createForgeMcpServer();
  const transport = new StdioServerTransport();
  await server.connect(transport);
}

main().catch((err) => {
  process.stderr.write(`[forge-mcp] 启动失败: ${err instanceof Error ? err.stack ?? err.message : String(err)}\n`);
  process.exit(1);
});
