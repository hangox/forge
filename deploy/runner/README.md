# Forge Linux Docker Runner 部署指南

本目录提供 Forge Linux Docker Runner 的生产容器构建定义（`Dockerfile`）、配置模板（`runner.example.toml`）与标准编排（`docker-compose.yml`）。

## 1. 宿主机前置准备

1. **Docker Engine**：推荐 `20.10.10+`（镜像内置静态 `docker:27-cli`，已验证可与 `24.x`、`27.x`、`29.x` 宿主机 daemon 正常握手）。
2. **宿主机工作空间与缓存目录**：
   DooD（Docker-outside-of-Docker）模式下，Runner 会将工作空间路径透传给宿主 Docker daemon 挂载到构建容器内，因此**宿主机路径必须与容器内挂载路径完全一致**（默认 `/srv/forge`），并且缓存目录必须预先按容器非 root UID（默认 `1000:1000`）赋权：

   ```bash
   sudo mkdir -p /srv/forge/ws /srv/forge/cache
   sudo chown -R 1000:1000 /srv/forge
   ```

   如果项目 `.forge/config.toml` 中声明了命名卷或缓存目录（例如 `[[cache]] volume = "forge-cache-demo"`），接入前请先在各匹配标签的节点预建并赋权对应缓存目录或 Docker named volume。

## 2. 准备配置文件

```bash
cp runner.example.toml runner.toml
chmod 600 runner.toml
```

编辑 `runner.toml`，重点核对：
- `[manager].url` 与 `bootstrap_key`（须与 Manager `FORGE_BOOTSTRAP_KEY` 一致）
- `[runner].name`、`http_url`（必须是 Manager 与客户端可达的节点真实 IP/域名）与 `tags`（例如 `["linux", "android-docker"]`）
- `[runner].workspace_uid` / `workspace_gid`（与构建容器内非 root `user` 一致，默认 `1000`）

## 3. 启动 Runner（双轨方式任选其一）

### 方式 A：使用 GHCR 预构建镜像（推荐）

```bash
# 拉取指定版本或 latest 镜像并后台启动
FORGE_VERSION=latest docker compose up -d
docker compose logs -f
```

### 方式 B：从本地源码构建镜像（离线/二次开发）

在 `docker-compose.yml` 中取消 `build:` 段落注释，或直接在 `forge/` 根目录构建后启动：

```bash
# 在 forge 仓库根目录执行
docker build -f deploy/runner/Dockerfile -t ghcr.io/hangox/forge-runner:latest .
cd deploy/runner && docker compose up -d
```

## 4. 校验节点就绪

- 查看节点日志确认已注册并开始向 Manager 发送心跳：`docker compose logs --tail=50 forge-runner`
- 访问 Runner 健康检查端点：`curl -fsS http://127.0.0.1:7979/healthz`
- 在 Manager Web 控制台 `/runners` 页面确认节点状态为在线且 `tags` 与 `protocol` 显示正常。
