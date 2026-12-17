---
name: forge-test
description: >-
  forge 仓库的 Rust 本地编译、构建缓存、测试与验收入口。协调并发编译与构建目录生命周期；根据改动选择 Rust、manager 契约/模型/数据库、Web Playwright、CLI/IDE 和安装分发测试；启动真实三端 Docker 环回、做故障注入、逐台真实构建及 iOS native 验收，并分诊测试失败与环境问题。当用户说“Rust 编译”“编译一下”“编译慢”“target 太大”“构建缓存”“并发编译”“跑测试”“这个改动怎么验证”“测一下远程构建”“e2e”“验收”“测 iOS”“验证 native runner”“测试挂了”“补回归测试”，或准备分派会触发 Rust 编译的并发任务时使用。
---

# forge 测试与验收

**先明确要证明什么，再选能暴露这个错误的最小测试层，最后才上真实工程或三端环回。** 一次绿色退出必须能回答“具体哪条链路被测到了”。

---

## 一、Rust 本地编译与并发资源约定

**运行 Cargo 或分派会触发 Rust 编译的并发任务前，先执行本节。**

1. **先核当前参数**：读取 `rust-toolchain.toml`（Rust `1.91+`）、根 `Cargo.toml` 的 profile 以及生效的 Cargo 配置 / `CARGO_TARGET_DIR`。
2. **先选最小有效范围，再补全量回归**：仅查语法与类型时优先 `cargo check -p <crate>`；需要行为证据时选对应 crate 单测或集成 binary；验证期间若源码再次改动，须重新判定受影响测试。
3. **同树复用，必要实验隔离**：同一工作树的日常编译与测试默认复用同一个 `target/`；只有多工作树并行或隔离实验时才显式指定独立的 `CARGO_TARGET_DIR`，结束后写明是保留复用还是使用 `trash` 清理。
4. **不随意改变全局编译策略**：保持日常 incremental 编译；不擅自切换链接器、修改 release 优化或禁用调试符号；不以 `cargo clean` 代替占用分析。

---

## 二、按改动范围选择回归集

以下命令在 `forge` 仓库根目录执行（Node 项目依赖未装时先 `npm ci`）：

| 改动范围 | 最小入口 | 交付前补验 |
|---|---|---|
| Rust 协议、Schema、Fixture | `cargo test -p forge-proto` | `npm --prefix manager run test:contract` |
| Runner 执行/同步/Native | `cargo test -p forge-runner` | 三端 Docker 环回或对应真机验收 |
| Client CLI/同步/产物拉取 | `cargo test -p forge-client` | `crates/forge-client/tests/` 集成用例 |
| Manager 协议契约 | `npm --prefix manager run test:contract` | `npm --prefix manager run typecheck` |
| Manager 状态机/调度 | `npm --prefix manager run test:model` | DB / HTTP 接线测试 |
| Manager 数据库/迁移 | `npm --prefix manager run test:db` | `schema-migration-parity.test.ts` + 全量 `npm test` |
| Manager HTTP 路由 | `npm --prefix manager run test:http` | 全量 `npm --prefix manager test` |
| Web 构建与 E2E | `npm --prefix manager/web run build` | `npm --prefix manager/web run e2e`（Playwright） |
| Web 静态服务/反代 | `node --test manager/web-server/server.test.mjs` | 核对 `/install.sh` 与 `/install.ps1` 非 HTML 回落 |
| CLI 安装脚本 | `bash scripts/test-forge-installer.sh` | `bash scripts/test-forge-installer-ps1.sh` |
| Antigravity / CC 插件 | `npm --prefix forge-agy-plugin test` | `bash scripts/check-skill-flags.sh` |
| Agent 配置与 Skills | `node scripts/check-agent-configs.ts --root .` | — |

常规完整回归（逐条记录退出码，不用前一条遮住后一条）：

```bash
cargo test --workspace
cargo clippy --workspace --all-targets --no-deps -- -A clippy::duplicated-attributes -D warnings
npm --prefix manager run typecheck
npm --prefix manager test
```

### 协议与 Schema 生成物检查

- `npm --prefix manager run schema:check`
- `npm --prefix manager run fixture-manifest:check`
- `npm --prefix manager run error-fixtures:check`
- `npm --prefix manager run semantics:check`

注意：`schema:check` 与 `fixture-manifest:check` 会先重写生成文件再比对 `git diff`，多并发改动期间注意避免把他人未提交协议变更混入。

---

## 三、本机三端 Docker 环回测试

实际编排位于 `tests/integration/compose.yaml`，脚本位于 `tests/integration/harness/`：

1. 启动前检查是否已有残留测试容器；无并行需求时复用，不盲目重复 `up`。
2. 每次 `up` 生成并记录唯一 `RUN_ID`，后续 `status`、场景脚本与 `down` 均显式传入 `--run-id "${RUN_ID}"`。
3. 无论成功、失败或超时，收尾都必须执行 `down --run-id "${RUN_ID}"` 并确认 `verify-clean.sh` 通过。

```bash
source tests/integration/harness/lib.sh
RUN_ID="$(gen_run_id)"
derive_forge_env "${RUN_ID}"
export FIXTURE_IMAGE_TAG="forge-test/fixture-executor:${RUN_ID}"

bash tests/integration/harness/env.sh up --run-id "${RUN_ID}"
bash tests/integration/harness/env.sh status --run-id "${RUN_ID}"
bash tests/integration/harness/check-marker.sh --run-id "${RUN_ID}"

# 运行特定场景（例如同步分片一致性）
node tests/integration/scenarios/sync-shard-consistency.mjs

# 拆除并校验零残留
bash tests/integration/harness/env.sh down --run-id "${RUN_ID}"
```

故障注入使用 `tests/integration/harness/inject.sh <category> <action>`（`proc` / `container` / `net` / `fs` / `git` / `barrier`），严格只作用于当前 `RUN_ID` 容器与临时目录。

---

## 四、真实构建与移动端验收准则

- **APK 产物三级验法**：优先 `adb install -r`；无设备退到 `aapt dump badging`；再退到 `unzip -t`，记录实际使用的验收层级。
- **iOS 产物验收**：核对 `.forge/outputs/` 目录树、manifest/hash/mode、`lipo -archs` 架构信息与 `xcrun simctl install booted`（模拟器场景）；跨机签名流程需保证远端 `CODE_SIGNING_ALLOWED=NO`，仅在本机钥匙串完成导出与 `codesign --verify`。
- **发布前集群验收**：确保当次发布候选版本在在线执行节点逐台跑通真实构建，核对 job/runner 身份、同步增量与产物回传，且停机或换进程前先查 Manager 是否仍有 `syncing` / `running` 任务。

---

## 五、失败分诊与交付口径

- **先证明探针合法**：遇到“没有/连不上/没变化”，先确认被测对象、接口、进程 PATH 与 URL 是否正确，为负面探针补正对照。
- **禁止改弱断言换绿**：修改测试断言或错误守卫时，必须用反例检验“更笨的实现是否也能通过”，并由另一位独立复核。
- **交付格式**：使用紧凑结果表（`场景/环境 | 执行命令与版本 | 原始结果/退出码 | 结论与边界`），明确写出未执行项与环境差异，不将部分通过合并写成“全绿”。
