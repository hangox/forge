# AGENTS.md

> 本文件是 Forge 开源引擎仓库研发规则的**唯一真相源**（Codex 与 Antigravity 原生自动加载；Claude Code 通过同目录 [CLAUDE.md](./CLAUDE.md) 内的 `@AGENTS.md` 自动引入）。

## 仓库定位与目录结构

Forge 是控制面与数据面解耦的分布式远程构建系统：**Manager（TypeScript）+ Runner（Rust）+ Client（Rust）+ IDE/AI 插件**。协议单一真相源在 `manager/schema/`，跨端契约夹具在 `fixtures/protocol/`。

| 目录 | 作用 |
|---|---|
| `crates/` | Rust workspace：`forge-proto`（协议生成）、`forge-runner`（执行节点）、`forge-client`（CLI 与本地观察台 `ui-app`）、`forge-plugin-git` / `forge-shim` 等 |
| `manager/` | Hono + Drizzle + SQLite 调度中心、协议 schema 与 React 管理台（`manager/web`、`manager/web-server`） |
| `schema/`、`fixtures/protocol/` | 自动生成的 JSON Schema 与跨端契约测试夹具 |
| `deploy/` | 容器与节点部署定义（`deploy/runner/`、`deploy/iroh-relay/`） |
| `android-studio-plugin/` | 原生 Android Studio / IntelliJ 插件（`com.hangox.intellij.forge`） |
| `macos-runner-admin/` | macOS 原生 Runner 菜单栏管理应用（`ForgeRunnerAdmin.app`，与命令行配置平权） |
| `forge-cc-plugin/` | 供 Claude Code（`.claude-plugin/`）与 Codex（`.codex-plugin/`）使用的构建 skill 与状态条 hook |
| `forge-agy-plugin/` | 供 Antigravity 使用的原生插件与 MCP App 实时构建进度面板 |
| `tests/integration/` | Docker Compose 三端环回集成测试与场景验证 |
| `scripts/` | 架构/配置/安装脚本验证守卫 |

> 如果你是为团队**部署和运维** Forge 集群，请使用配套模板仓库 **`hangox/forge-workspace`**（以本仓作为 `forge/` 子模块），从根目录加载 `forge-bootstrap` / `forge-deploy` / `iroh-relay-deploy` / `forge-admin` 等运维 Skills。

## Forge 插件与 CLI 约束

1. 三端插件 manifest（`forge-cc-plugin/.claude-plugin/plugin.json`、`forge-cc-plugin/.codex-plugin/plugin.json`、`forge-agy-plugin/plugin/.antigravity-plugin/plugin.json`）的版本由发版 CI 写入，禁止手改。插件不内嵌大型 CLI 二进制，安装脚本联网从 Manager 自服务接口拉取。
2. Manager 地址优先级为环境变量 `FORGE_MANAGER_URL`，其次当前工程 `.forge/config.toml` 的 `manager_url`；不要把二进制、Token 或签名产物塞进插件仓库。
3. 接入工程应将触发 Forge 构建的规则写入宿主指令文件（推荐单源 `AGENTS.md` + `CLAUDE.md` 单行 `@AGENTS.md`），具体构建配方唯一写入 `.forge/recipe.md`。
4. `forge-cc-plugin` 内的 `SKILL.md` flag 表是面向日常构建的白名单，正文须 `<= 24,000` bytes；修改插件前运行 `bash scripts/check-skill-flags.sh`。
5. 修改 `forge-agy-plugin/` 后须运行 `npm --prefix forge-agy-plugin run typecheck && npm --prefix forge-agy-plugin run build && npm --prefix forge-agy-plugin test`。

## 本地构建与常规验证

```bash
# 1. Rust workspace（仓库根）
cargo build --workspace
cargo test --workspace

# 2. Manager 控制面与契约校验
cd manager && npm ci && npm run typecheck && npm test

# 3. 验证三端 Agent 配置与 Skills 一致性
node scripts/check-agent-configs.ts --root .
```

三端 Docker 环回集成测试严格遵守生命周期纪律：

1. 启动前先检查现有 Compose 测试环境；无独立并行需求时复用，避免盲目重复 `env.sh up`。
2. 每次 `up` 保存唯一 `RUN_ID`，后续 `status`、场景脚本和 `down` 均显式传入 `--run-id "${RUN_ID}"`。
3. 成功、失败或超时都必须执行 `down --run-id "${RUN_ID}"` 并确认 `verify-clean.sh` 通过。

## 覆盖网架构红线

Tailscale、ZeroTier 等覆盖网**不是** Forge 运行的前提。架构判据只有一句：**拔掉覆盖网后系统还能运行吗？**

- 禁止将覆盖网地址写死进注册信息、配置默认值或“必须依赖”的方案中。
- 允许 Iroh 自动发现覆盖网接口作为直连加速候选；拔掉后系统可通过公网打洞或自建 Iroh Relay 无缝继续工作。

## 研发与协作强路由

| 场景 | 优先加载 Skill |
|---|---|
| Rust 编译资源协调、测试分层、Docker 环回与真机验收 | `forge-test` |
| Git 分支同步、worktree 生命周期、大文件与 LFS 判定 | `forge-git` |
| 排障纪律、探针有效性、测试语义审查、共享树规则 | `forge-discipline` |
| 文档组织、索引维护与待办规范 | `forge-docs` |
| `manager/web` 与 `crates/forge-client/ui-app` 前端设计系统 | `web-design` |

## 排错与验收硬门

1. 下结论（尤其是否定结论）时，必须同时给出搜索范围、实际执行命令与原始输出；先证明探针在正确对象上合法。
2. 修改测试语义、错误守卫或 lint 放行时，必须独立复核是否变相放宽了断言以换取绿灯。
3. 共享工作树禁止 `reset --hard`、`git checkout <file>`、`git clean`、`git commit --amend`；采用精确 `git add` → 核对 index → `commit`。
4. 修改任何 `AGENTS.md`、`CLAUDE.md` 或 `.claude/skills/` / `.agents/skills/` 后，必须运行 `node scripts/check-agent-configs.ts --root .` 验证单跳相对软链、双目录 1:1 对称与 YAML frontmatter 合法性。
