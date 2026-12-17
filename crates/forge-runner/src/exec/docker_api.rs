//! Docker Engine API 客户端（unix socket 直连），供多步 task 的计划执行路径使用。
//!
//! # 为什么不用 `docker` CLI（32 号 §4.3 spike，2026-09-11 实测）
//!
//! 计划执行需要**步骤结束判定**与**退出码归属**，这两件事 CLI 都给不了：spike 实测
//! `docker exec` CLI 在「基础设施失败」与「步骤 exit 1」上**退出码完全同形**（都是 `rc=1`），
//! 只能解析 stderr 文本；而 Engine API 侧两者零重叠——步骤失败一律 `HTTP 200 + ExitCode`，
//! 基础设施失败一律非 2xx 或连接层异常。⇒ 见 `docs/design/32-Docker执行多步task.md` §4.3.2。
//!
//! # 三条实测约束，直接决定了本模块的形状
//!
//! 1. 🔴 **不要用流 EOF 判定步骤结束**。实测：`ExitCode` 可用的时刻 == 附着流 EOF 的时刻 ==
//!    该步 stdout 全部持有者释放的时刻（本机还被 ~2.0s 上界截断）。两者是同一个事件，
//!    所以读流**只用于日志**，结束判定一律走 [`DockerApi::inspect_exec`]。
//! 2. 🔴 **`Running == false` 单独不足以判定"结束了"**：尚未 start 的 exec 同样是
//!    `Running=false`，此时 `ExitCode` 是 null。判定式必须是 **`ExitCode != null`**。
//! 3. 🔴 **每次请求必须带自己的超时**。daemon 会在 exec 收尾窗口里把 `inspect` 请求挂住
//!    （实测单次 2.0s；并发负载下见过 13.5s）。不给超时的话，一次被挂住的请求会让整个
//!    轮询循环静默停摆，而输出上看起来只是"轮询没再打印"。
//!
//! # 不用第三方 docker SDK 的理由
//!
//! 需要的端点是固定的一小组（容器增删起停查、exec 建/起/查），协议本身是普通 HTTP/1.1；
//! 而 spike 已经把本机 daemon 的两个非标准行为钉死了（即使发了 `Connection: close` 也回
//! chunked；exec start 是 hijack 的长连接 + 8 字节帧头多路复用流）。引一个 SDK 仍要处理
//! 这些，还得为它写一份依赖理由。⇒ 手写这一层，代价是几百行，收益是每个字节都在我们手里。

// ⚠️ 本模块是**先落地的一层地基**：端点会由计划执行器（`exec/docker_plan.rs`）消费。
// 在那之前有一批端点"定义了但还没有调用方"，二进制 crate 会据此报 dead_code。这里显式
// allow 并把范围写清楚，**不要**用删端点的方式让警告消失——那是把"还没接线"当成"不需要"。
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// 单次 HTTP 请求的默认超时。取值理由：spike 实测 daemon 在 exec 收尾窗口会挂住请求
/// （单次最长 2.0s 是正常路径），而并发负载下见过 13.5s。默认给到 30s 是为了不误杀正常的
/// 慢响应；**调用方对轮询路径应当传更小的值**（`inspect_exec` 的调用点自己决定）。
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// 判定"这个 exec 结束了"的轮询间隔。100ms 是 spike 里用的值：对本机 ~2s 的收尾窗口来说
/// 足够密，又不至于把 daemon 打满。
pub const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 客户端错误。**这里刻意把两类失败分开**——32 号 §六 要求"某步进程非零退出"与
/// "exec 本身失败（容器已不在、daemon 报错）"是两种不同的结果，前者是该步骤失败，
/// 后者是执行中断。类型上分开，调用方就不必靠解析消息文本去猜。
#[derive(Debug)]
pub enum ApiError {
    /// 传输层/服务端错误：socket 连不上、请求超时、HTTP 非 2xx。**不是**步骤的退出码。
    Infra { path: String, detail: String },
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Infra { path, detail } => write!(f, "docker API 调用失败（{path}）：{detail}"),
        }
    }
}

impl std::error::Error for ApiError {}

fn infra(path: &str, detail: impl std::fmt::Display) -> ApiError {
    ApiError::Infra {
        path: path.to_string(),
        detail: detail.to_string(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// wire 类型
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct VersionInfo {
    #[serde(rename = "Version")]
    pub version: String,
    #[serde(rename = "ApiVersion", default)]
    pub api_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct HostConfig {
    #[serde(rename = "Binds", skip_serializing_if = "Vec::is_empty")]
    pub binds: Vec<String>,
    #[serde(rename = "NetworkMode", skip_serializing_if = "Option::is_none")]
    pub network_mode: Option<String>,
    /// 交给 docker 自带的 tini 做 PID1 的僵尸回收。32 号 §4.3.1 ⑦ 实测：`--init` 与自带 pause
    /// **都能**回收僵尸，但 `--init` 不能替代 pause（tini 需要一个存在于镜像里的命令）。
    /// 因而这里是"可选叠加"，不是主选。
    #[serde(rename = "Init", skip_serializing_if = "Option::is_none")]
    pub init: Option<bool>,
    #[serde(rename = "NanoCpus", skip_serializing_if = "Option::is_none")]
    pub nano_cpus: Option<i64>,
    #[serde(rename = "Memory", skip_serializing_if = "Option::is_none")]
    pub memory: Option<i64>,
    #[serde(rename = "CpusetCpus", skip_serializing_if = "Option::is_none")]
    pub cpuset_cpus: Option<String>,
    #[serde(rename = "ExtraHosts", skip_serializing_if = "Vec::is_empty")]
    pub extra_hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateContainerRequest {
    #[serde(rename = "Image")]
    pub image: String,
    #[serde(rename = "Cmd")]
    pub cmd: Vec<String>,
    /// 计划执行路径把它设成只读挂进来的 `forge-pause`；旧单发路径不设（用镜像自带 entrypoint）。
    #[serde(rename = "Entrypoint", skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(rename = "Env")]
    pub env: Vec<String>,
    #[serde(rename = "WorkingDir", skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// `docker run --user` 对应的是 ContainerConfig 顶层字段（不是 HostConfig）。
    #[serde(rename = "User", skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(rename = "Labels")]
    pub labels: HashMap<String, String>,
    #[serde(rename = "HostConfig")]
    pub host_config: HostConfig,
}

#[derive(Debug, Deserialize)]
pub struct CreateContainerResponse {
    #[serde(rename = "Id")]
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContainerSummary {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Names", default)]
    pub names: Vec<String>,
    #[serde(rename = "State", default)]
    pub state: String,
    #[serde(rename = "Labels", default)]
    pub labels: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecCreateRequest {
    #[serde(rename = "AttachStdout")]
    pub attach_stdout: bool,
    #[serde(rename = "AttachStderr")]
    pub attach_stderr: bool,
    #[serde(rename = "Tty")]
    pub tty: bool,
    #[serde(rename = "Cmd")]
    pub cmd: Vec<String>,
    #[serde(rename = "Env", skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(rename = "WorkingDir", skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExecCreateResponse {
    #[serde(rename = "Id")]
    pub id: String,
}

/// `GET /exec/{id}/json` 的响应。只取本模块关心的两个字段。
///
/// 🔴 `exit_code` 为 `None` **同时**覆盖"尚未 start"与"已 start 但未结束"两种情形——
/// 这正是"判定式必须是 `ExitCode != null` 而不是 `Running == false`"在类型上的落点。
#[derive(Debug, Clone, Deserialize)]
pub struct ExecInspect {
    #[serde(rename = "Running")]
    pub running: bool,
    #[serde(rename = "ExitCode", default)]
    pub exit_code: Option<i64>,
    #[serde(rename = "Pid", default)]
    pub pid: u32,
}

impl ExecInspect {
    /// 这个 exec 是否**真的**结束了。见 `ExecInspect::exit_code` 的注释。
    pub fn finished(&self) -> bool {
        self.exit_code.is_some()
    }
}

/// 附着流的一个分片。docker 的多路复用格式是 `[stream_type:1][000][size:4BE][payload]`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamChunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

// ─────────────────────────────────────────────────────────────────────────────
// HTTP over unix socket
// ─────────────────────────────────────────────────────────────────────────────

struct RawResponse {
    status: u16,
    headers: HashMap<String, String>,
    /// 响应头之后的**剩余字节**（可能已含部分 body；hijack 的流也从这里开始）。
    rest: Vec<u8>,
}

/// 百分号编码。只需要处理 docker 的 `filters` 查询参数（JSON 字符串里含 `{`/`"`/`[` 等）。
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn read_response_head(stream: &mut UnixStream, pre: Vec<u8>) -> Result<RawResponse> {
    let mut buf = pre;
    loop {
        if let Some(idx) = find_subslice(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..idx]).to_string();
            let rest = buf[idx + 4..].to_vec();
            let mut lines = head.split("\r\n");
            let status_line = lines.next().unwrap_or_default();
            let status = status_line
                .split(' ')
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| anyhow!("docker API 返回了无法解析的状态行: {status_line:?}"))?;
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            return Ok(RawResponse {
                status,
                headers,
                rest,
            });
        }
        let mut chunk = [0u8; 8192];
        let n = stream
            .read(&mut chunk)
            .await
            .context("读取 docker API 响应头失败")?;
        if n == 0 {
            bail!(
                "docker API 在响应头读全之前关闭了连接（已读到 {} 字节）",
                buf.len()
            );
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 按 `Content-Length` 或 `Transfer-Encoding: chunked` 读全 body。
///
/// ⚠️ 为什么要判 chunked：本机 daemon 即使收到 `Connection: close` 也回 chunked（spike 实测），
/// 不 de-chunk 就会拿到 `1273\r\n{...}` 这种前缀、`serde_json` 解析失败，表现为
/// "daemon 返回了非 JSON"——一个与被测对象无关的假象。
async fn read_body(stream: &mut UnixStream, resp: &RawResponse) -> Result<Vec<u8>> {
    let chunked = resp
        .headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    let mut buf = resp.rest.clone();
    if chunked {
        loop {
            if let Some(end) = try_decode_chunked(&buf)? {
                return Ok(end);
            }
            let mut chunk = [0u8; 8192];
            let n = stream
                .read(&mut chunk)
                .await
                .context("读取 docker API chunked body 失败")?;
            if n == 0 {
                bail!("docker API 在 chunked body 读完之前关闭了连接");
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    let want = match resp
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        Some(n) => n,
        // 没有 Content-Length 也没有 chunked：只能读到 EOF。docker 的 JSON 端点不会这样，
        // 但宁可读到底也不要静默截断。
        None => {
            let mut chunk = [0u8; 8192];
            loop {
                let n = stream
                    .read(&mut chunk)
                    .await
                    .context("读取 docker API body 失败")?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            return Ok(buf);
        }
    };
    while buf.len() < want {
        let mut chunk = [0u8; 8192];
        let n = stream
            .read(&mut chunk)
            .await
            .context("读取 docker API body 失败")?;
        if n == 0 {
            bail!(
                "docker API body 未读全（期望 {want} 字节，实读 {}）",
                buf.len()
            );
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    buf.truncate(want);
    Ok(buf)
}

/// 尝试解码 chunked；数据不完整时返回 `None`（调用方继续读）。
///
/// 🔴 **每一次切分都必须先证明那一段在缓冲区里**。这里踩过一次真 bug（由 `docker_plan` 的
/// 活体测试抓到，`range start index N out of range for slice of length M`）：原实现解完一个
/// chunk 就让 `i = 起始 + 长度 + 2`（跳过结尾 CRLF），却没有先确认那 2 字节 CRLF 已经到达
/// ⇒ **TCP 分片边界正好落在 chunk 结尾的 CRLF 之前时直接 panic**。
/// 它不是在"数据异常"时才发生，而是在正常网络下随机发生——这正是活体测试（而不是 mock）
/// 才能抓到的那一类：mock 总是把一个完整的 chunk 一次性喂进来。
fn try_decode_chunked(buf: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        if i >= buf.len() {
            return Ok(None); // 下一段的长度行还没到
        }
        let Some(nl_rel) = find_subslice(&buf[i..], b"\r\n") else {
            return Ok(None);
        };
        let nl = i + nl_rel;
        let size_str = String::from_utf8_lossy(&buf[i..nl]);
        let size_str = size_str.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else {
            bail!("docker API 返回了非法的 chunk 长度: {size_str:?}");
        };
        if size == 0 {
            return Ok(Some(out));
        }
        let start = nl + 2;
        let end = start + size;
        if end > buf.len() {
            return Ok(None); // chunk 数据还没读全
        }
        out.extend_from_slice(&buf[start..end]);
        // 数据后面**必须**跟着 CRLF，而且它可能还没到——先证明它到了再切。
        if end + 2 > buf.len() {
            return Ok(None);
        }
        if &buf[end..end + 2] != b"\r\n" {
            bail!("docker API 的 chunked 编码里 chunk 数据后面不是 CRLF（缓冲区位置 {end}）");
        }
        i = end + 2;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 客户端
// ─────────────────────────────────────────────────────────────────────────────

/// 计划执行路径的附着流句柄：`POST /exec/{id}/start` 的 hijacked 连接。
///
/// 只负责把字节按 8 字节帧头解多路复用；**不要**用它的 EOF 当作步骤结束——见模块头 §1。
pub struct ExecStream {
    stream: UnixStream,
    pending: Vec<u8>,
    finished: bool,
}

impl ExecStream {
    /// 取下一个分片。返回 `Ok(None)` 表示流结束（EOF 或解析不出更多完整帧）。
    pub async fn next_chunk(&mut self) -> Result<Option<StreamChunk>> {
        loop {
            if let Some(chunk) = self.try_parse_frame()? {
                return Ok(Some(chunk));
            }
            if self.finished {
                return Ok(None);
            }
            let mut buf = [0u8; 8192];
            let n = self
                .stream
                .read(&mut buf)
                .await
                .context("读取 exec 附着流失败")?;
            if n == 0 {
                self.finished = true;
                continue;
            }
            self.pending.extend_from_slice(&buf[..n]);
        }
    }

    fn try_parse_frame(&mut self) -> Result<Option<StreamChunk>> {
        if self.pending.len() < 8 {
            return Ok(None);
        }
        let kind = self.pending[0];
        let size = u32::from_be_bytes([
            self.pending[4],
            self.pending[5],
            self.pending[6],
            self.pending[7],
        ]) as usize;
        if self.pending.len() < 8 + size {
            return Ok(None);
        }
        let payload = self.pending[8..8 + size].to_vec();
        self.pending.drain(..8 + size);
        Ok(Some(match kind {
            2 => StreamChunk::Stderr(payload),
            _ => StreamChunk::Stdout(payload),
        }))
    }

    /// 已经收下、但还没被解成帧的残余字节数。收尾时用来判断"还有没有没落盘的输出"。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

#[derive(Debug, Clone)]
pub struct DockerApi {
    socket: PathBuf,
    http_timeout: Duration,
}

impl Default for DockerApi {
    fn default() -> Self {
        Self::new(default_socket_path())
    }
}

/// 解析 daemon socket 路径：优先 `DOCKER_HOST`（形如 `unix:///path`），否则用 docker 的默认值。
///
/// 🔴 **不要写死路径**：本机 OrbStack 在 `~/.orbstack/run/docker.sock`，生产 DooD 挂的是
/// `/var/run/docker.sock`（32 号 §4.3.1 ⑨ 把这条列为"会影响结论的环境差异"）。
pub fn default_socket_path() -> PathBuf {
    // 写成 let-chain 而不是嵌套 if：`clippy::collapsible_if` 在 -D warnings 下会拦下嵌套版本。
    if let Ok(host) = std::env::var("DOCKER_HOST")
        && let Some(path) = host.strip_prefix("unix://")
    {
        return PathBuf::from(path);
    }
    PathBuf::from("/var/run/docker.sock")
}

impl DockerApi {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            http_timeout: DEFAULT_HTTP_TIMEOUT,
        }
    }

    pub fn with_http_timeout(mut self, timeout: Duration) -> Self {
        self.http_timeout = timeout;
        self
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    async fn connect(&self) -> Result<UnixStream, ApiError> {
        UnixStream::connect(&self.socket).await.map_err(|err| {
            infra(
                "connect",
                format!(
                    "连不上 docker daemon（socket={}）：{err}。daemon 没起或 socket 路径不对？",
                    self.socket.display()
                ),
            )
        })
    }

    // ── 端点 ────────────────────────────────────────────────────────────────

    pub async fn version(&self) -> Result<VersionInfo, ApiError> {
        let bytes = self.simple_get("/version").await?;
        serde_json::from_slice(&bytes).map_err(|e| infra("/version", format!("解析响应失败: {e}")))
    }

    async fn simple_get(&self, path: &str) -> Result<Vec<u8>, ApiError> {
        let fut = async {
            let mut stream = self.connect().await?;
            let head =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|e| infra(path, format!("发送请求失败: {e}")))?;
            let resp = read_response_head(&mut stream, Vec::new())
                .await
                .map_err(|e| infra(path, format!("{e:#}")))?;
            let bytes = read_body(&mut stream, &resp)
                .await
                .map_err(|e| infra(path, format!("{e:#}")))?;
            if !(200..300).contains(&resp.status) {
                let msg = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| {
                        v.get("message")
                            .and_then(|m| m.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
                return Err(infra(path, format!("HTTP {}：{msg}", resp.status)));
            }
            Ok(bytes)
        };
        tokio::time::timeout(self.http_timeout, fut)
            .await
            .map_err(|_| {
                infra(
                    path,
                    format!("请求超时（{}ms）", self.http_timeout.as_millis()),
                )
            })?
    }

    async fn send_json(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, ApiError> {
        self.send_body(method, path, "application/json", body).await
    }

    /// 发一个任意 `Content-Type` 的请求体。
    ///
    /// 存在的理由只有一个：`POST /images/create?fromSrc=-`（等价于 `docker import`）的 body
    /// 是**一个 tar 流**，不是 JSON。有了它，runner 就能在**本机零镜像**的情况下造出一个只含
    /// `forge-pause` 的极小镜像——D2 启动自检需要"一个内容为空的镜像"，而全新机器上可能
    /// 一个镜像都没有，又不能假定能访问 registry（见 `pause_program.rs` 里的说明）。
    async fn send_body(
        &self,
        method: &str,
        path: &str,
        content_type: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, ApiError> {
        let fut = async {
            let mut stream = self.connect().await?;
            let payload = body.unwrap_or_default();
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Content-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|e| infra(path, format!("发送请求头失败: {e}")))?;
            if !payload.is_empty() {
                stream
                    .write_all(&payload)
                    .await
                    .map_err(|e| infra(path, format!("发送请求体失败: {e}")))?;
            }
            let resp = read_response_head(&mut stream, Vec::new())
                .await
                .map_err(|e| infra(path, format!("{e:#}")))?;
            let bytes = read_body(&mut stream, &resp)
                .await
                .map_err(|e| infra(path, format!("{e:#}")))?;
            if !(200..300).contains(&resp.status) {
                let msg = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| {
                        v.get("message")
                            .and_then(|m| m.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_string());
                return Err(infra(path, format!("HTTP {}：{msg}", resp.status)));
            }
            Ok(bytes)
        };
        tokio::time::timeout(self.http_timeout, fut)
            .await
            .map_err(|_| {
                infra(
                    path,
                    format!("请求超时（{}ms）", self.http_timeout.as_millis()),
                )
            })?
    }

    /// `POST /containers/{name}/exec` —— 建一个 exec。**不启动**。
    pub async fn create_exec(
        &self,
        container: &str,
        req: &ExecCreateRequest,
    ) -> Result<String, ApiError> {
        let path = format!("/containers/{container}/exec");
        let body = serde_json::to_vec(req)
            .map_err(|e| infra(&path, format!("序列化 exec 配置失败: {e}")))?;
        let bytes = self.send_json("POST", &path, Some(body)).await?;
        let parsed: ExecCreateResponse = serde_json::from_slice(&bytes)
            .map_err(|e| infra(&path, format!("解析响应失败: {e}")))?;
        Ok(parsed.id)
    }

    /// `POST /exec/{id}/start`（`Detach: true`）——不附着，只让这一步跑起来。
    ///
    /// 用于"不需要日志"的步骤，或测试里刻意隔离掉附着流这一层。
    pub async fn start_exec_detached(&self, exec_id: &str) -> Result<(), ApiError> {
        let path = format!("/exec/{exec_id}/start");
        self.send_json("POST", &path, Some(br#"{"Detach":true}"#.to_vec()))
            .await?;
        Ok(())
    }

    /// `POST /exec/{id}/start`（`Detach: false`）——返回附着流句柄。
    ///
    /// 这个连接是 hijack 的长连接：响应头之后就是 8 字节帧头的多路复用流。
    /// 🔴 它的 EOF **不是**步骤结束的判据（见模块头 §1），只用来取日志。
    pub async fn start_exec_stream(&self, exec_id: &str) -> Result<ExecStream, ApiError> {
        let path = format!("/exec/{exec_id}/start");
        let mut stream = self.connect().await?;
        let body = br#"{"Detach":false}"#.to_vec();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(|e| infra(&path, format!("发送请求头失败: {e}")))?;
        stream
            .write_all(&body)
            .await
            .map_err(|e| infra(&path, format!("发送请求体失败: {e}")))?;

        // 头必须读到——它同时告诉我们这次 start 是否被接受（404 = 容器/exec 不在了）。
        let resp = tokio::time::timeout(
            self.http_timeout,
            read_response_head(&mut stream, Vec::new()),
        )
        .await
        .map_err(|_| {
            infra(
                &path,
                format!("读响应头超时（{}ms）", self.http_timeout.as_millis()),
            )
        })?
        .map_err(|e| infra(&path, format!("{e:#}")))?;
        if resp.status != 200 {
            let msg = String::from_utf8_lossy(&resp.rest).trim().to_string();
            return Err(infra(&path, format!("HTTP {}：{msg}", resp.status)));
        }
        Ok(ExecStream {
            stream,
            pending: resp.rest,
            finished: false,
        })
    }

    /// `GET /exec/{id}/json`。
    ///
    /// ⚠️ 这个请求会被 daemon 挂住（见模块头 §3），所以它**总是**带自己的超时；超时返回
    /// [`ApiError::Infra`]，调用方按"这次没问到"处理、下一轮再问，不要当成步骤失败。
    pub async fn inspect_exec(
        &self,
        exec_id: &str,
        timeout: Duration,
    ) -> Result<ExecInspect, ApiError> {
        let path = format!("/exec/{exec_id}/json");
        let fut = self.simple_get(&path);
        let bytes = tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| infra(&path, format!("inspect 超时（{}ms）", timeout.as_millis())))??;
        serde_json::from_slice(&bytes).map_err(|e| infra(&path, format!("解析响应失败: {e}")))
    }

    /// 轮询直到这个 exec **真的**结束（`ExitCode` 非 null），返回终值。
    ///
    /// `budget` 是给整段轮询的上界；单次 `inspect` 的超时取 `min(budget, 5s)`——见模块头 §3。
    pub async fn wait_exec(
        &self,
        exec_id: &str,
        budget: Duration,
    ) -> Result<ExecInspect, ApiError> {
        let per_call = budget
            .min(Duration::from_secs(5))
            .max(Duration::from_millis(500));
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            match self.inspect_exec(exec_id, per_call).await {
                Ok(info) if info.finished() => return Ok(info),
                Ok(_) => {}
                // 单次 inspect 失败/超时不是步骤失败：记录后继续轮询，直到预算耗尽。
                Err(err) => tracing::debug!(exec_id, error = %err, "exec inspect 未返回，继续轮询"),
            }
            if tokio::time::Instant::now() >= deadline {
                return self.inspect_exec(exec_id, per_call).await;
            }
            tokio::time::sleep(EXEC_POLL_INTERVAL).await;
        }
    }

    /// `POST /containers/create?name=<name>`
    pub async fn create_container(
        &self,
        name: &str,
        req: &CreateContainerRequest,
    ) -> Result<String, ApiError> {
        let path = format!("/containers/create?name={name}");
        let body = serde_json::to_vec(req)
            .map_err(|e| infra(&path, format!("序列化容器配置失败: {e}")))?;
        let bytes = self.send_json("POST", &path, Some(body)).await?;
        let parsed: CreateContainerResponse = serde_json::from_slice(&bytes)
            .map_err(|e| infra(&path, format!("解析响应失败: {e}")))?;
        Ok(parsed.id)
    }

    pub async fn start_container(&self, id: &str) -> Result<(), ApiError> {
        let path = format!("/containers/{id}/start");
        self.send_json("POST", &path, None).await?;
        Ok(())
    }

    /// `POST /containers/{id}/stop?t=<secs>`。返回 `Ok(())` 表示 daemon 确认容器已停。
    pub async fn stop_container(&self, id: &str, grace_secs: u32) -> Result<(), ApiError> {
        let path = format!("/containers/{id}/stop?t={grace_secs}");
        self.send_json("POST", &path, None).await?;
        Ok(())
    }

    /// `DELETE /containers/{id}?force=1&v=1`
    pub async fn remove_container(
        &self,
        id: &str,
        force: bool,
        volumes: bool,
    ) -> Result<(), ApiError> {
        let path = format!(
            "/containers/{id}?force={}&v={}",
            if force { 1 } else { 0 },
            if volumes { 1 } else { 0 }
        );
        self.send_json("DELETE", &path, None).await?;
        Ok(())
    }

    /// `POST /images/create?fromSrc=-&repo=<repo>&tag=<tag>` —— 等价于 `docker import`。
    ///
    /// `rootfs_tar` 是**文件系统 tar**（不是镜像 tar，没有 manifest）：解出来就是镜像的根。
    /// 用来造一个只含 `forge-pause` 的极小镜像，**不需要任何 registry**。
    pub async fn import_image(
        &self,
        repo: &str,
        tag: &str,
        rootfs_tar: Vec<u8>,
    ) -> Result<(), ApiError> {
        let path = format!(
            "/images/create?fromSrc=-&repo={}&tag={}",
            percent_encode(repo),
            percent_encode(tag)
        );
        self.send_body("POST", &path, "application/x-tar", Some(rootfs_tar))
            .await?;
        Ok(())
    }

    /// `DELETE /images/{name}`（按 `repo:tag`）。返回 `Ok(false)` 表示 daemon 拒绝（例如镜像
    /// 仍被某个容器引用）——那**不是**错误，调用方按 best-effort 处理，不要因此把自检判失败。
    pub async fn remove_image(&self, name: &str) -> Result<bool, ApiError> {
        let path = format!("/images/{}", percent_encode(name));
        match self
            .send_body("DELETE", &path, "application/json", None)
            .await
        {
            Ok(_) => Ok(true),
            Err(ApiError::Infra { detail, .. })
                if detail.contains("HTTP 409") || detail.contains("conflict") =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    /// 按标签枚举容器（含已停止的）。`label` 形如 `forge.runner=run_xxx` 或裸 `forge.spike`。
    ///
    /// 32 号 §五 的崩溃恢复就靠它：容器名 + 标签可确证归属，所以"runner 死了但容器还在"
    /// 能被安全清理，不需要 Host 路径那套 recovery-required 阻断。
    pub async fn list_containers_by_label(
        &self,
        label: &str,
    ) -> Result<Vec<ContainerSummary>, ApiError> {
        let filters = serde_json::json!({ "label": [label] }).to_string();
        let path = format!(
            "/containers/json?all=1&filters={}",
            percent_encode(&filters)
        );
        let bytes = self.simple_get(&path).await?;
        serde_json::from_slice(&bytes).map_err(|e| infra(&path, format!("解析响应失败: {e}")))
    }

    /// `GET /containers/{id}/json` 的原始响应（`State.Status` / `State.Running` 等由调用方取）。
    pub async fn inspect_container(&self, id: &str) -> Result<serde_json::Value, ApiError> {
        let path = format!("/containers/{id}/json");
        let bytes = self.simple_get(&path).await?;
        serde_json::from_slice(&bytes).map_err(|e| infra(&path, format!("解析响应失败: {e}")))
    }
}

/// 把 `POST /containers/create` 的错误细分成"名字已存在"——恢复清理时要用它区分
/// "残留容器还在"与"别的原因建不出来"。
pub fn is_name_conflict(err: &ApiError) -> bool {
    matches!(err, ApiError::Infra { detail, .. } if detail.contains("Conflict") || detail.contains("already in use"))
}

/// 容器是否处于 running。
pub fn container_is_running(inspect: &serde_json::Value) -> Result<bool> {
    inspect
        .get("State")
        .and_then(|s| s.get("Running"))
        .and_then(|r| r.as_bool())
        .ok_or_else(|| anyhow!("inspect 响应里没有 State.Running：{}", inspect))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_subslice_finds_and_misses() {
        assert_eq!(find_subslice(b"abcdef", b"cd"), Some(2));
        assert_eq!(find_subslice(b"abcdef", b"zz"), None);
        assert_eq!(
            find_subslice(b"ab", b"abc"),
            None,
            "needle 比 haystack 长时必须不 panic 且返回 None"
        );
    }

    #[test]
    fn percent_encode_escapes_json_punctuation() {
        let encoded = percent_encode(r#"{"label":["a=b"]}"#);
        assert!(!encoded.contains('{') && !encoded.contains('"') && !encoded.contains('['));
        assert!(encoded.starts_with("%7B"));
    }

    #[test]
    fn chunked_decoder_handles_complete_and_partial_input() {
        let full = b"5\r\nhello\r\n0\r\n\r\n";
        assert_eq!(try_decode_chunked(full).unwrap(), Some(b"hello".to_vec()));
        // 数据不完整 ⇒ None（调用方继续读），**不能**当成"空 body"——那会把"还没读完"
        // 静默地读成"读完了，内容为空"。
        let partial = b"5\r\nhel";
        assert_eq!(try_decode_chunked(partial).unwrap(), None);
    }

    /// 🔴 回归钉：**分片边界落在 chunk 数据与结尾 CRLF 之间时不得 panic**。
    ///
    /// 这是 `docker_plan` 的活体测试抓到的真 bug 的最小复现：原实现解完数据就直接
    /// `i = 起始 + 长度 + 2` 跳过 CRLF，没确认那 2 字节到了 ⇒ 越界 panic
    /// （`range start index N out of range for slice of length M`）。
    /// 触发条件不是"数据异常"，而是**正常的 TCP 分片**——所以 mock 测不出来
    /// （mock 总是一次喂一个完整 chunk），这也是这组用例存在的意义。
    #[test]
    fn chunked_decoder_never_panics_on_a_split_boundary() {
        let full = b"5\r\nhello\r\n0\r\n\r\n".to_vec();
        // 从头到尾每一个前缀都必须要么解出一个值、要么说"还没读全"，**一个都不许 panic**。
        let mut completed_at: Option<usize> = None;
        for cut in 0..=full.len() {
            let got = try_decode_chunked(&full[..cut]);
            assert!(
                got.is_ok(),
                "前缀 {cut} 字节时报错了（应当只是'没读全'）：{got:?}"
            );
            match got.unwrap() {
                Some(body) => {
                    assert_eq!(body, b"hello".to_vec(), "前缀 {cut} 字节解出了错的内容");
                    if completed_at.is_none() {
                        completed_at = Some(cut);
                    }
                }
                None => assert!(
                    completed_at.is_none(),
                    "前缀 {cut} 字节时又变成'没读全'了——解出成果之后不该回退"
                ),
            }
        }
        // ⚠️ 这条断言**刻意不是"只有完整长度才算完"**：终止块 `0\r\n` 一到（第 13 字节）就可以
        // 宣布读完，不必等它后面那个收尾 CRLF。第一版把期望写成"前缀短于全长都必须 None"，
        // 然后这条测试失败了——那是**期望写错**，不是解码器错。钉住"终止块一到即完成"这个
        // 语义比钉住某个具体长度更有意义：长度随报文变，语义不随。
        assert_eq!(
            completed_at,
            Some(13),
            "`0\\r\\n` 终止块到达的位置（13）变了，说明解码语义被改动了"
        );
    }

    /// 数据后面的 CRLF 缺失或损坏时要**报错**，而不是把后续字节当成新的长度行——
    /// 后者会把一个损坏的响应静默解成一份"看起来正常"的数据。
    #[test]
    fn chunked_decoder_rejects_bad_trailer() {
        let bad = b"5\r\nhelloXX0\r\n\r\n";
        assert!(
            try_decode_chunked(bad).is_err(),
            "chunk 数据后面不是 CRLF 时必须报错"
        );
    }

    #[test]
    fn exec_inspect_finished_only_when_exit_code_present() {
        // 🔴 这三条是本模块最重要的一条不变量的回归钉：`Running == false` 在
        // "尚未 start" 与 "已结束" 两种情形下**相同**，只有 ExitCode 能区分。
        let not_started: ExecInspect =
            serde_json::from_str(r#"{"Running":false,"ExitCode":null,"Pid":0}"#).unwrap();
        let finished: ExecInspect =
            serde_json::from_str(r#"{"Running":false,"ExitCode":0,"Pid":0}"#).unwrap();
        let running: ExecInspect =
            serde_json::from_str(r#"{"Running":true,"ExitCode":null,"Pid":123}"#).unwrap();
        assert!(
            !not_started.finished(),
            "尚未 start 的 exec 不能被判定为已结束"
        );
        assert!(finished.finished());
        assert!(!running.finished());
        assert_eq!(
            not_started.running, finished.running,
            "两者的 Running 相同——这正是不能用它判定的原因"
        );
    }

    #[test]
    fn exec_inspect_parses_nonzero_exit_codes() {
        let failed: ExecInspect =
            serde_json::from_str(r#"{"Running":false,"ExitCode":42,"Pid":0}"#).unwrap();
        assert_eq!(failed.exit_code, Some(42));
        let killed: ExecInspect =
            serde_json::from_str(r#"{"Running":false,"ExitCode":137,"Pid":0}"#).unwrap();
        assert_eq!(killed.exit_code, Some(137), "SIGKILL 的 128+9 必须原样保留");
    }

    #[test]
    fn default_socket_path_respects_docker_host() {
        // 这个测试不能改全局环境变量（其它测试并发跑时会互相影响），只断言默认分支的形状。
        let path = default_socket_path();
        assert!(path.is_absolute(), "socket 路径必须是绝对路径：{path:?}");
    }
}

/// 对着**真 daemon** 的活体测试。
///
/// # 为什么这一层必须跑活体
///
/// 32 号 §4.3 spike 得出的三条约束全是**服务端行为**，用 mock 测等于没测：chunked 编码、
/// exec start 的 hijack 流、`ExitCode` 的可得时机。mock 会把"我以为服务端会这样"再确认一遍。
///
/// # 环境不可用时
///
/// 跳过，但**大声说出"跳过了"**——静默跳过的测试与通过的测试在 `cargo test` 输出里一模一样
/// （CLAUDE.md §㊵）。跳过时打印带 `SKIP` 标记的整行，包含**为什么跳**（daemon 不可达 /
/// 镜像不存在），这样读者能判断"跳过"是不是他预期的那种。
///
/// ⚠️ forge-runner 是纯 bin crate（没有 `lib.rs`），所以这些测试只能放在 crate 内，
/// 不能用 `tests/` 集成测试——集成测试需要 `use forge_runner::...`，而 bin crate 没有可
/// 引用的库目标。这是刻意的现状，不是遗漏。
#[cfg(test)]
mod live_tests {
    use super::*;

    /// 本模块所有测试容器的统一标签。收尾靠**按标签枚举**，不靠"记得删"。
    const TEST_LABEL: &str = "forge.test=docker-api-live";

    fn test_image() -> String {
        std::env::var("FORGE_TEST_DOCKER_IMAGE").unwrap_or_else(|_| "node:22.16.0-slim".to_string())
    }

    /// 探一遍 daemon 与镜像；不可用则打印 SKIP 并返回 None。
    async fn live_api(case: &str) -> Option<(DockerApi, String)> {
        let api = DockerApi::default();
        if let Err(err) = api.version().await {
            eprintln!(
                "SKIP [{case}]：docker daemon 不可达（socket={}）—— {err}",
                api.socket_path().display()
            );
            return None;
        }
        let probe_name = format!("forge-api-live-probe-{}", std::process::id());
        let probe = CreateContainerRequest {
            image: test_image(),
            cmd: vec!["true".to_string()],
            entrypoint: None,
            env: Vec::new(),
            working_dir: None,
            user: None,
            labels: HashMap::new(),
            host_config: HostConfig::default(),
        };
        match api.create_container(&probe_name, &probe).await {
            Ok(_) => {
                let _ = api.remove_container(&probe_name, true, true).await;
            }
            Err(err) => {
                eprintln!(
                    "SKIP [{case}]：镜像 {} 不可用 —— {err}（可用 FORGE_TEST_DOCKER_IMAGE 覆盖）",
                    test_image()
                );
                return None;
            }
        }
        Some((api, format!("forge-api-live-{}", std::process::id())))
    }

    /// 收尾：只清**带本测试标签**的容器（不动其它任何东西）。
    async fn cleanup(api: &DockerApi) {
        if let Ok(list) = api.list_containers_by_label(TEST_LABEL).await {
            for c in list {
                let _ = api.remove_container(&c.id, true, true).await;
            }
        }
    }

    fn container_spec(cmd: Vec<&str>) -> CreateContainerRequest {
        let mut labels = HashMap::new();
        labels.insert("forge.test".to_string(), "docker-api-live".to_string());
        CreateContainerRequest {
            image: test_image(),
            cmd: cmd.into_iter().map(str::to_string).collect(),
            entrypoint: None,
            env: Vec::new(),
            working_dir: None,
            user: None,
            labels,
            host_config: HostConfig::default(),
        }
    }

    fn exec_spec(cmd: Vec<&str>) -> ExecCreateRequest {
        ExecCreateRequest {
            attach_stdout: true,
            attach_stderr: true,
            tty: false,
            cmd: cmd.into_iter().map(str::to_string).collect(),
            env: Vec::new(),
            working_dir: None,
        }
    }

    async fn run_step(api: &DockerApi, container: &str, cmd: Vec<&str>) -> i64 {
        let exec_id = api
            .create_exec(container, &exec_spec(cmd))
            .await
            .expect("建 exec 应成功");
        api.start_exec_detached(&exec_id)
            .await
            .expect("start exec 应成功");
        let info = api
            .wait_exec(&exec_id, Duration::from_secs(20))
            .await
            .expect("等待 exec 结束应成功");
        assert!(
            info.finished(),
            "wait_exec 返回时必须已经 finished()，得到 {info:?}"
        );
        info.exit_code.expect("finished 时 ExitCode 必须存在")
    }

    /// 🔴 最核心的一条：**步骤自己的退出码被原样取回**。这是 32 号 §六 里
    /// "某步失败 = `failedStep` + 实际 exitCode"的数据来源。
    #[tokio::test]
    async fn live_exec_reports_step_exit_code_verbatim() {
        let Some((api, name)) = live_api("exit_code").await else {
            return;
        };
        let id = api
            .create_container(&name, &container_spec(vec!["sleep", "3600"]))
            .await
            .expect("建容器应成功");
        api.start_container(&id).await.expect("启动容器应成功");

        assert_eq!(run_step(&api, &name, vec!["sh", "-c", "exit 0"]).await, 0);
        assert_eq!(run_step(&api, &name, vec!["sh", "-c", "exit 1"]).await, 1);
        // 42 是刻意挑的：CLI 路径下 `docker exec` 也原样透传非零码，但它**同时**用 rc=1
        // 表示"容器不存在 / daemon 不可达"，所以只有 42 这种值才能证明拿到的是**进程的**码。
        assert_eq!(run_step(&api, &name, vec!["sh", "-c", "exit 42"]).await, 42);

        cleanup(&api).await;
    }

    /// 🔴 第二条：**基础设施失败不是退出码**。32 号 §六 要求"某步失败"与"exec 本身失败"
    /// 是两个事实；这条测试是那个区分的回归钉——它在类型上就分得开，调用方不必解析错误文本。
    #[tokio::test]
    async fn live_infra_failure_never_looks_like_a_step_failure() {
        let Some((api, _name)) = live_api("infra").await else {
            return;
        };

        let err = api
            .create_exec(
                "forge-api-live-definitely-not-a-container",
                &exec_spec(vec!["echo", "hi"]),
            )
            .await
            .expect_err("对不存在的容器建 exec 必须失败");
        let ApiError::Infra { detail, .. } = &err;
        assert!(
            detail.contains("404") || detail.contains("No such container"),
            "必须是可辨认的 infra 失败（HTTP 404 / No such container），实际：{detail}"
        );

        // 对照（§㊺：先证明探针能看到区别）：同一个 daemon 上，真正的步骤失败走 Ok(1)，不走 Err。
        let Some((api2, name2)) = live_api("infra-control").await else {
            return;
        };
        let id = api2
            .create_container(&name2, &container_spec(vec!["sleep", "3600"]))
            .await
            .expect("建容器应成功");
        api2.start_container(&id).await.expect("启动容器应成功");
        assert_eq!(
            run_step(&api2, &name2, vec!["sh", "-c", "exit 1"]).await,
            1,
            "步骤失败必须是 Ok(1)，不是 Err"
        );

        cleanup(&api2).await;
    }

    /// 第三条：`ExitCode` 未出现前不能被当成"结束"。
    /// 🔴 防的是一个会**静默走错分支**的实现：只看 `Running == false` 的话，
    /// "尚未 start 的 exec"会被读成"已经结束、退出码未知"。
    #[tokio::test]
    async fn live_not_yet_started_exec_is_not_finished() {
        let Some((api, name)) = live_api("not_started").await else {
            return;
        };
        let id = api
            .create_container(&name, &container_spec(vec!["sleep", "3600"]))
            .await
            .expect("建容器应成功");
        api.start_container(&id).await.expect("启动容器应成功");

        let exec_id = api
            .create_exec(&name, &exec_spec(vec!["echo", "hi"]))
            .await
            .expect("建 exec 应成功");
        let before = api
            .inspect_exec(&exec_id, Duration::from_secs(5))
            .await
            .expect("inspect 应成功");
        assert!(
            !before.finished(),
            "尚未 start 的 exec 不能被判为已结束：{before:?}"
        );
        assert!(
            !before.running,
            "尚未 start 时 Running 也是 false —— 这正是不能用它判定的原因"
        );

        cleanup(&api).await;
    }

    /// 第四条：附着流能按 stdout/stderr 分流；且**流只用来取日志**——
    /// 结束判定一律走 `wait_exec`（32 号 §4.3.1 ①③：两者是同一个事件，别把流 EOF 当信号）。
    #[tokio::test]
    async fn live_exec_stream_separates_stdout_and_stderr() {
        let Some((api, name)) = live_api("stream").await else {
            return;
        };
        let id = api
            .create_container(&name, &container_spec(vec!["sleep", "3600"]))
            .await
            .expect("建容器应成功");
        api.start_container(&id).await.expect("启动容器应成功");

        let exec_id = api
            .create_exec(
                &name,
                &exec_spec(vec![
                    "sh",
                    "-c",
                    "echo to-stdout; echo to-stderr 1>&2; exit 7",
                ]),
            )
            .await
            .expect("建 exec 应成功");
        let mut stream = api
            .start_exec_stream(&exec_id)
            .await
            .expect("start 附着流应成功");

        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        while let Some(chunk) = stream.next_chunk().await.expect("读流不应失败") {
            match chunk {
                StreamChunk::Stdout(b) => stdout.extend_from_slice(&b),
                StreamChunk::Stderr(b) => stderr.extend_from_slice(&b),
            }
        }
        let stdout = String::from_utf8_lossy(&stdout).to_string();
        let stderr = String::from_utf8_lossy(&stderr).to_string();
        assert!(
            stdout.contains("to-stdout"),
            "stdout 分片应含 to-stdout，实际 {stdout:?}"
        );
        assert!(
            stderr.contains("to-stderr"),
            "stderr 分片应含 to-stderr，实际 {stderr:?}"
        );
        assert!(
            !stdout.contains("to-stderr") && !stderr.contains("to-stdout"),
            "两个流不能串味"
        );

        // 退出码仍然从 inspect 取，不依赖流。
        let info = api
            .wait_exec(&exec_id, Duration::from_secs(20))
            .await
            .expect("等待结束应成功");
        assert_eq!(info.exit_code, Some(7));

        cleanup(&api).await;
    }

    /// 第五条：按标签枚举能找回**已停止**的容器。32 号 §五 的崩溃恢复完全建立在这条上
    /// （runner 死了但容器还在，靠标签确证归属再清理）。
    #[tokio::test]
    async fn live_list_by_label_finds_stopped_containers() {
        let Some((api, name)) = live_api("label").await else {
            return;
        };
        let id = api
            .create_container(&name, &container_spec(vec!["true"]))
            .await
            .expect("建容器应成功");
        api.start_container(&id).await.expect("启动容器应成功");
        for _ in 0..50 {
            let inspect = api.inspect_container(&id).await.expect("inspect 应成功");
            if !container_is_running(&inspect).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let found = api
            .list_containers_by_label(TEST_LABEL)
            .await
            .expect("按标签枚举应成功");
        assert!(
            found.iter().any(|c| c.id == id),
            "枚举必须能看见已停止的容器（all=1）——否则崩溃恢复会漏掉它们。找到 {} 个",
            found.len()
        );

        cleanup(&api).await;
        let after = api
            .list_containers_by_label(TEST_LABEL)
            .await
            .expect("清理后枚举应成功");
        assert!(
            after.is_empty(),
            "清理后不应再有本测试的容器，实际剩 {} 个",
            after.len()
        );
    }
}
