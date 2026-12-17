//! runner 本地正向代理监听（#36）——构建容器的 `HTTP_PROXY`/`HTTPS_PROXY` 指向的就是这个
//! 端口。**必须是真正的 HTTP 正向代理协议**（支持 `CONNECT` + 绝对 URI 形式的普通请求），
//! 不是随便发明一个自定义协议——`HTTP_PROXY`/`HTTPS_PROXY` 这两个环境变量是 gradle/maven
//! 乃至几乎所有 HTTP 客户端库的通用约定，它们发出的请求天然就是这个形状，runner 这一端
//! 必须照着这个既有协议接，不是"设计"出来的选择。
//!
//! 【只解析到能知道拨号目标为止，不做完整的 HTTP 报文解析】这不是一个真正的代理服务器
//! （不改写请求、不缓存、不管超时重试这些代理的常规职责）——它唯一的工作是"看一眼请求要
//! 去哪，然后把原始字节整个转发给 client 侧去拨号、把响应字节原样转发回来"，本质是一个
//! "先偷看一行/一小段头、之后整条连接都是透明字节管道"的中继，不是完整实现 RFC 7230。

use std::io;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// 一次构建容器发起的代理连接，解析出的拨号目标 + 后续该怎么继续处理。
pub struct ParsedRequest {
    pub host: String,
    pub port: u16,
    pub kind: RequestKind,
}

pub enum RequestKind {
    /// `CONNECT host:port HTTP/1.1`（HTTPS 场景）——CONNECT 请求本身的行 + 头部**已经被
    /// 完整读掉且丢弃**（它们是代理协议的信封，不是隧道要传输的内容），client 侧拨号成功
    /// 后需要先回一句 `200 Connection Established`，之后才是纯粹的字节隧道（通常是 TLS
    ///握手开始）。
    Connect,
    /// 普通 HTTP 请求（`GET http://host/path HTTP/1.1` 这种绝对 URI 形式）——**#44：不再
    /// 原样透传**。曾经的实现只读第一行、原样保留绝对 URI 转发，理由是 RFC 7230 §5.3.2
    /// 规定源站必须接受 absolute-form——这个 RFC 解读本身没错，但 deploy-runner 实测过
    /// 现实里不是所有源站都真的照做：Python `http.server` 会把整个绝对 URI 当文件路径去
    /// 找，返回 404，而同一个请求改成 origin-form 就是 200。这种失败模式最难排查——中继
    /// 链路本身完全正常（连通是对的），只是请求形状让目标"看起来"404 了，容易被误判成
    /// 中继又坏了。真实 Nexus（当前 gradle/maven 主场景）两种形式都 200，所以这条不是
    /// 阻塞项，但作为健壮性收尾，改成参考 squid/nginx/tinyproxy 的标准做法：转发前把
    /// 请求行改写成 origin-form（只留 path+query），并显式写一份 `Host` 头（值取自请求行
    /// 里 absolute-URI 的 authority，权威来源就是这个，不信任/丢弃客户端自己可能带的
    /// `Host` 头，避免一份请求里出现两份 `Host` 触发 RFC 7230 §5.4 规定的 400）——行为对
    /// 目标服务器来说就跟真的直连一样，不再依赖对方对 absolute-form 的支持程度。只影响
    /// 这条明文 HTTP 转发路径，不影响上面的 `Connect`（HTTPS 隧道，目标根本看不到代理层）。
    /// `rewritten` 存的是"改写后的请求行 + 头部 + 结尾空行"这一整段字节，body（如果有）
    /// 还没被读，会在拨号成功后随着通用字节泵原样往下游走，这里不碰。
    Forward { rewritten: Vec<u8> },
}

/// 读取一个新代理连接的起始部分，判断出目标 `host:port` 和该按 `CONNECT` 隧道模式还是
/// 普通转发模式处理。`reader` 由调用方创建并在后续原始字节转发阶段继续复用同一个
/// `BufReader`（**不能中途换成裸 `TcpStream` 读**——`BufReader` 内部缓冲区里可能已经
/// 预读了超出这一行范围的字节，换掉读取端会丢失这部分数据，见调用方 `serve_connection`
/// 的说明）。
pub async fn read_proxy_request(reader: &mut BufReader<TcpStream>) -> io::Result<ParsedRequest> {
    let mut first_line = Vec::new();
    let n = reader.read_until(b'\n', &mut first_line).await?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "relay proxy: 连接在读到任何请求行之前就关闭了"));
    }
    let line_text = std::str::from_utf8(&first_line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: 请求行不是合法 UTF-8: {e}")))?.trim_end();
    let mut parts = line_text.split(' ');
    let method = parts.next().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "relay proxy: 请求行是空的"))?;
    let target = parts.next().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: 请求行缺少目标: {line_text:?}")))?;
    // HTTP 版本号——真实客户端总会带这一段（HTTP_PROXY/HTTPS_PROXY 消费方是 gradle/maven
    // 这类正经 HTTP 库，不是手写的裸 socket），但解析它不是"能不能拨号"的必要条件，缺了
    // 就宽松地按 HTTP/1.1 处理，不因为这个次要字段拒绝整个请求。
    let version = parts.next().unwrap_or("HTTP/1.1");

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_connect_authority(target)?;
        // CONNECT 请求的头部对隧道本身没有意义（没有 body，只是走个过场的几行头），读到
        // 空行为止、原样丢弃——不转发给目标，目标根本不知道"代理协议"这一层的存在。
        discard_headers_until_blank_line(reader).await?;
        Ok(ParsedRequest { host, port, kind: RequestKind::Connect })
    } else {
        let (host, port, authority, origin_form_target) = parse_absolute_uri_target(target)?;
        let rewritten = read_and_rewrite_forward_headers(reader, method, version, &origin_form_target, &authority).await?;
        Ok(ParsedRequest { host, port, kind: RequestKind::Forward { rewritten } })
    }
}

/// `CONNECT` 的目标是裸 `host:port`（没有 scheme）。**已知限制，故意不处理**：IPv6 字面量
/// 按 HTTP 规范应该写成 `[::1]:8080`（方括号是为了消歧义，IPv6 地址本身含冒号），这里直接
/// 按最后一个 `:` 切分，不识别方括号形式——真实场景（内网 Nexus/仓库，见 #36 任务背景）
/// 目前都是纯 IPv4/主机名，IPv6 目标不在这次范围内，出现时会在这里报格式错误，不是静默
/// 拨错地址。
fn parse_connect_authority(target: &str) -> io::Result<(String, u16)> {
    let (host, port_str) = target.rsplit_once(':').ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: CONNECT 目标缺少端口: {target:?}")))?;
    let port = port_str.parse::<u16>().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: CONNECT 目标端口不是合法数字: {port_str:?}")))?;
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: CONNECT 目标缺少主机名: {target:?}")));
    }
    Ok((host.to_string(), port))
}

/// 普通请求的目标是绝对 URI（`http://host[:port]/path...`）——拆成三样东西：拨号用的
/// `(host, port)`、写回 `Host` 头用的原始 authority 文本（`host[:port]`，保留客户端怎么写
/// 就怎么用，不是拿数字 host/port 重新拼一份可能跟原文大小写/写法不一致的字符串）、改写成
/// origin-form 之后的请求目标（只留 path+query）。没写端口时按 scheme 补默认端口
/// （http→80，https→443——虽然 HTTPS 场景实际上几乎总是走 `CONNECT`，这里仍然处理一下，
/// 不留一个"永远不会真的发生所以懒得处理"的分支）。没写 path 时（`http://host` 这种）
/// origin-form 目标按 RFC 7230 §5.3.1 补成 `/`，不是留空——空字符串不是一个合法的
/// request-target。
fn parse_absolute_uri_target(target: &str) -> io::Result<(String, u16, String, String)> {
    let (scheme, rest) = if let Some(r) = target.strip_prefix("http://") {
        ("http", r)
    } else if let Some(r) = target.strip_prefix("https://") {
        ("https", r)
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: 不是绝对 URI 形式的请求目标（且不是 CONNECT）: {target:?}")));
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: 绝对 URI 缺少主机名: {target:?}")));
    }
    let origin_form_target = if authority_end == rest.len() { "/".to_string() } else { rest[authority_end..].to_string() };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            let port = port_str.parse::<u16>().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("relay proxy: URI 端口不是合法数字: {port_str:?}")))?;
            (host.to_string(), port)
        }
        None => {
            let default_port = if scheme == "https" { 443 } else { 80 };
            (authority.to_string(), default_port)
        }
    };
    Ok((host, port, authority.to_string(), origin_form_target))
}

/// #44：读完 absolute-form 请求剩下的头部（首行已经在调用方读完、解析完），拼出改写后的
/// origin-form 请求行 + 单一显式 `Host` 头（值是调用方传进来的 authority 原文，权威来源
/// 就是它）+ 其余头部原样保留（顺序、大小写、原始换行符不变）+ 结尾空行。客户端自己可能
/// 带的 `Host` 头会被丢弃、不转发——留着会跟我们已经写好的这份重复，一份请求出现两个
/// `Host` 头是 RFC 7230 §5.4 明确禁止的（"a server MUST respond with 400"），不是无害的
/// 冗余。返回值只到头部结束，body（如果有）还没被读，调用方之后走通用字节泵原样透传，
/// 这里不碰。
async fn read_and_rewrite_forward_headers(reader: &mut BufReader<TcpStream>, method: &str, version: &str, origin_form_target: &str, host_header_value: &str) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(format!("{method} {origin_form_target} {version}\r\n").as_bytes());
    out.extend_from_slice(format!("Host: {host_header_value}\r\n").as_bytes());
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "relay proxy: 连接在请求头读完之前就关闭了"));
        }
        // 【跟上面 discard_headers_until_blank_line 故意不同】那边用 unwrap_or_default
        // （空字符串）没问题，因为那些头部反正整段都要丢弃；这里的头部要原样转发，如果
        // 读不出合法 UTF-8 就不能让 trimmed 变成空字符串——那样会被下面误判成"空行"，
        // 提前把这一行以及之后所有还没读到的真实头部行都错当成 body，破坏整个请求。用一个
        // 明确非空、且不会撞上"host:"前缀判断的占位符（不影响下面两个判断的结果），真正
        // 转发的还是原始字节 `line`，不是这个占位符。
        let trimmed = std::str::from_utf8(&line).unwrap_or("x").trim_end();
        if trimmed.is_empty() {
            out.extend_from_slice(b"\r\n");
            return Ok(out);
        }
        if trimmed.to_ascii_lowercase().starts_with("host:") {
            continue; // 见函数文档注释——统一用上面已经写好的那份 Host，不重复。
        }
        out.extend_from_slice(&line);
    }
}

/// 逐行读到第一个空行（`\r\n` 或裸 `\n`）为止，全部丢弃——CONNECT 请求头部处理专用。
async fn discard_headers_until_blank_line(reader: &mut BufReader<TcpStream>) -> io::Result<()> {
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "relay proxy: 连接在 CONNECT 头部读完之前就关闭了"));
        }
        let trimmed = std::str::from_utf8(&line).unwrap_or_default().trim_end();
        if trimmed.is_empty() {
            return Ok(());
        }
    }
}

/// 拨号成功后，对 `CONNECT` 请求要回这一句——**必须在确认 client 侧真的拨通了之后才发**
/// （不能提前发，那是在骗构建容器"已经连上了"）。普通转发请求不需要任何等价的握手响应，
/// 目标服务器的真实响应本身就是构建容器期待读到的东西。
pub async fn write_connect_established(stream: &mut BufReader<TcpStream>) -> io::Result<()> {
    stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await
}

/// 拨号失败时，尽力给构建容器一个能被 HTTP 客户端库理解的"连接失败"响应，而不是直接断线
/// 让它去猜是不是网络抖了。**"尽力"**：如果这句都写失败（对端可能已经自己断了），直接
/// 忽略——反正接下来这条连接本来就要关掉，没有必要为了报告一个失败又报出第二个失败。
pub async fn write_open_failed_response(stream: &mut BufReader<TcpStream>, reason: &str) {
    let body = format!("relay: 无法连接目标: {reason}");
    let response = format!("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = stream.write_all(response.as_bytes()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// 起一对真实内存互联的 TCP 连接——直接测 `read_proxy_request` 得用真实
    /// `BufReader<TcpStream>`（函数签名就是这个具体类型，不是抽象成 trait，跟这个函数
    /// 只服务一个真实调用场景一致，不需要为了可测试性額外抽象一层）。
    async fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connect_fut = TcpStream::connect(addr);
        let (accept_res, connect_res) = tokio::join!(listener.accept(), connect_fut);
        (accept_res.unwrap().0, connect_res.unwrap())
    }

    #[tokio::test]
    async fn parses_connect_request_and_discards_its_headers() {
        let (server_side, mut client_side) = connected_pair().await;
        client_side.write_all(b"CONNECT 10.0.7.238:8081 HTTP/1.1\r\nHost: 10.0.7.238:8081\r\nProxy-Connection: Keep-Alive\r\n\r\n").await.unwrap();

        let mut reader = BufReader::new(server_side);
        let parsed = read_proxy_request(&mut reader).await.expect("解析不应失败");
        assert_eq!(parsed.host, "10.0.7.238");
        assert_eq!(parsed.port, 8081);
        assert!(matches!(parsed.kind, RequestKind::Connect));
    }

    /// 【#44 的核心回归测试】absolute-form 请求行不再原样透传，而是改写成 origin-form +
    /// 显式 `Host` 头；客户端自己带的 `Host`（这里故意写了一个跟 URI authority 不一样的
    /// 值，模拟"客户端头和 URI 不一致"这种真实可能发生的情况）应该被丢弃、不重复出现，
    /// 其余头部原样保留、顺序不变。
    #[tokio::test]
    async fn rewrites_absolute_form_forward_request_to_origin_form_with_a_single_explicit_host_header() {
        let (server_side, mut client_side) = connected_pair().await;
        client_side.write_all(b"GET http://10.0.7.238:8081/repo/some/path HTTP/1.1\r\nHost: some-other-host:1\r\nUser-Agent: test-agent\r\n\r\n").await.unwrap();

        let mut reader = BufReader::new(server_side);
        let parsed = read_proxy_request(&mut reader).await.expect("解析不应失败");
        assert_eq!(parsed.host, "10.0.7.238");
        assert_eq!(parsed.port, 8081);
        match parsed.kind {
            RequestKind::Forward { rewritten } => {
                assert_eq!(
                    rewritten,
                    b"GET /repo/some/path HTTP/1.1\r\nHost: 10.0.7.238:8081\r\nUser-Agent: test-agent\r\n\r\n".to_vec(),
                    "请求行应该改写成 origin-form；Host 头应该用 URI 里的 authority（不是客户端自己带的那份，且只应该出现一次）；其余头部原样保留"
                );
            }
            RequestKind::Connect => panic!("不应该被识别成 CONNECT"),
        }
    }

    #[tokio::test]
    async fn absolute_uri_without_explicit_port_defaults_by_scheme() {
        let (server_side, mut client_side) = connected_pair().await;
        client_side.write_all(b"GET http://repo.internal/path HTTP/1.1\r\n\r\n").await.unwrap();
        let mut reader = BufReader::new(server_side);
        let parsed = read_proxy_request(&mut reader).await.expect("解析不应失败");
        assert_eq!(parsed.host, "repo.internal");
        assert_eq!(parsed.port, 80, "http 且没写端口应该默认 80");
    }

    /// 没写 path 的 absolute-URI（`http://host` 这种）改写成 origin-form 时必须补成 `/`，
    /// 不能留空——空字符串不是一个合法的 HTTP request-target。`Host` 头这里用的是没有
    /// 端口的原始 authority（客户端本来就没写端口，改写不应该凭空造一个）。
    #[tokio::test]
    async fn absolute_uri_without_a_path_rewrites_the_origin_form_target_to_a_single_slash() {
        let (server_side, mut client_side) = connected_pair().await;
        client_side.write_all(b"GET http://repo.internal HTTP/1.1\r\n\r\n").await.unwrap();
        let mut reader = BufReader::new(server_side);
        let parsed = read_proxy_request(&mut reader).await.expect("解析不应失败");
        match parsed.kind {
            RequestKind::Forward { rewritten } => {
                assert_eq!(rewritten, b"GET / HTTP/1.1\r\nHost: repo.internal\r\n\r\n".to_vec());
            }
            RequestKind::Connect => panic!("不应该被识别成 CONNECT"),
        }
    }

    #[tokio::test]
    async fn rejects_a_request_target_that_is_neither_connect_nor_absolute_uri() {
        let (server_side, mut client_side) = connected_pair().await;
        // 相对路径形式（没有走真正代理该有的绝对 URI），不是 relay proxy 能处理的形状。
        client_side.write_all(b"GET /just/a/path HTTP/1.1\r\n").await.unwrap();
        let mut reader = BufReader::new(server_side);
        let result = read_proxy_request(&mut reader).await;
        assert!(result.is_err(), "非 CONNECT、非绝对 URI 的请求应该报错，不能假装能处理");
    }

    /// 【正确性关键测试】验证"复用同一个 BufReader，不能中途换成裸流读"这条约束真的成立——
    /// 如果读完首行之后紧跟着的字节（比如 CONNECT 之后的隧道负载）用一个新建的裸
    /// `TcpStream` 读取会读不到（已经被 `BufReader` 预读进内部缓冲区了），必须继续用同一个
    /// `BufReader` 才能读到。
    #[tokio::test]
    async fn buffered_bytes_beyond_the_first_line_are_not_lost_when_continuing_to_read_from_the_same_reader() {
        let (server_side, mut client_side) = connected_pair().await;
        client_side.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n\r\nTLS-CLIENT-HELLO-BYTES-FOLLOW").await.unwrap();

        let mut reader = BufReader::new(server_side);
        let parsed = read_proxy_request(&mut reader).await.expect("解析不应失败");
        assert!(matches!(parsed.kind, RequestKind::Connect));

        // CONNECT 头部已经被 discard 掉，但紧随其后、属于隧道负载的字节不应该丢——
        // 继续用同一个 reader 读，应该能读到它们。
        let mut rest = vec![0u8; "TLS-CLIENT-HELLO-BYTES-FOLLOW".len()];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut rest).await.expect("应该能读到 CONNECT 之后紧跟的隧道负载字节，没有因为换读取端而丢失");
        assert_eq!(&rest, b"TLS-CLIENT-HELLO-BYTES-FOLLOW");
    }
}
