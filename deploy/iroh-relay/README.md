# iroh-relay 部署（办公网内测试场景）

自建 iroh-relay 容器，版本冻结 **1.0.3**（`docs/design/13-05`）。本轮（13-08 第二步）
只在 **runner-linux-1** 与 **runner-linux-2** 各起一个独立容器，供 CC 组 / GL 组 / 开发机在
公司办公网段内使用；**runner-linux-3 不跑，作纯 runner 对照**。不对公网开放端口、不改
防火墙规则。

> 与 13-05 生产规格的差异：本轮用 `--dev` 模式（纯 HTTP、3340 端口、无 TLS），access
> 用 `shared_token`。TLS / Manager access callout / metrics 对外 / QUIC address discovery
> 均不在本轮范围。这些在生产化时按 13-05 补齐。

## 文件

| 文件 | 作用 |
|---|---|
| `Dockerfile` | 从固定 crate 构建 iroh-relay 1.0.3（builder stage 内 cargo install，宿主无 Rust 依赖） |
| `docker-compose.yml` | 单容器服务编排，独立于 forge-runner 进程 |
| `config.example.toml` | 配置文件模板（dev 模式 + shared_token） |
| `healthcheck.sh` | 容器健康检查（`GET /ping`） |

## 部署步骤（每台 runner 上执行）

```bash
# 1. 在 runner（x86_64）上构建镜像 —— 不从开发 Mac(arm64) 交叉生成（13-05 §3.2）
docker build -t forge-iroh-relay:1.0.3-r1 .

# 2. 生成配置 + 注入真实 token（env 覆盖 shared_token，不进仓库）
cp config.example.toml config.toml
export IROH_RELAY_ACCESS_TOKEN=<真实 token>

# 3. 起容器
docker compose up -d

# 4. 验证
docker compose ps                      # 健康
curl -fsS http://127.0.0.1:3340/ping   # 服务响应
```

## 端到端验证（synthetic probe）

容器健康检查只证明"服务在监听"，不证明 relay 转发链路正常（13-05 §7.2）。
端到端验证放在 CC 组测试节点阶段：两个 Iroh Endpoint 强制 relay-only 互连，
验证 ALPN echo 与吞吐。

## 停止/回滚

```bash
docker compose down            # 停容器
docker image rm forge-iroh-relay:1.0.3-r1   # 需要时删镜像
```
