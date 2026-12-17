//! `imp` 的 windows 实现——Named Pipe + 只允许当前用户的安全描述符（docs/design/34 §3.1）。
//!
//! ## 先讲意图
//!
//! Windows 上没有 unix domain socket。**唯一**与 unix socket 语义对得上的是命名管道：
//! 本机、内核对象、有名字可寻址、访问控制由对象的安全描述符决定。所以协议层（JSON Lines）
//! 一行不改，换的只是"怎么拿到这条字节流"。
//!
//! ## 这个文件里**没有**什么（判据与文案在 `daemon/pipe_policy.rs`）
//!
//! 判据表（哪些错误码算「对面不在了」）、诊断文案（T1 占名 / T2 冒充）、管道名的推导、几个
//! 时序常数、有界重试——这些都被搬到了**平台无关**的 `crate::daemon::pipe_policy`。理由只有
//! 一条：本文件整块是 `cfg(windows)`，写在这里的单测在本仓库现有 CI（Linux + macOS）上一次
//! 都不会被执行，而"Windows-only 用例到底测没测东西"正是没有被回答过的问题
//! （docs/design/34 批次 5 前置）。搬出去之后它们在**任何平台**上都能跑。
//!
//! ⇒ 改判据/改文案/改常数请去 `pipe_policy.rs`；这里只负责把真实的 Win32 调用接到那些决策上。
//! ⚠️ 搬走的是"能被判定的那一半"，**不是**"已经验收过"——真机语义仍见 docs/design/34 §5.2。
//!
//! 四条与 unix 的**结构性差异**（不是实现细节，写在这里免得下一个人以为漏做了）：
//!
//! 1. **没有文件系统实体**。没有"陈旧的 socket 文件"要清（`cleanup` 是空操作——管道是内核
//!    对象，最后一个句柄关闭时自动消失），也没有 `chmod 0600` 可做，访问控制只能靠安全
//!    描述符。
//! 2. **一个实例只能服务一条连接**。所以 `accept` 不是"从队列里取一个"，而是"当前这个
//!    instance 等到连接 → 立刻建下一个 instance"。这带来**两个**必须严格界定（而不是"大概
//!    很小所以不用管"）的时刻——它们的失效形态**不同**，兜底也不同：
//!
//!    | 时刻 | 管道上有可连的 instance？ | 客户端拿到 | 兜底 |
//!    |---|---|---|---|
//!    | 稳态换 instance（`accept` 里"连接已建立"→"下一条建好"） | 否 | `ERROR_PIPE_BUSY` | 客户端 `BUSY_RETRY_BUDGET`（2s）重试；`connect` 里那个循环是这条路径**唯一**的重试来源（tokio 的 `open` 是同步的，不内建等待） |
//!    | **补建失败**（`CreateNamedPipeW` 连 `REFILL_RETRY_BUDGET` 都失败） | 否 | 🔴 `ERROR_FILE_NOT_FOUND`（**最后一个 instance 关闭之后**才出现，见下） | **没有兜底**：那正是"daemon 没在跑"的信号（`cli/update.rs::socket_is_gone_error` 据此去换二进制）⇒ 所以这个预算必须短，超了就如实退出 |
//!
//!    ⚠️ **第二行的时刻要说准**：`ERROR_FILE_NOT_FOUND` 的窗口不是从"补建失败"那一刻开始的，
//!    而是从**最后一个 pipe instance 关闭**那一刻开始的——补建失败时刚交出去的那条 instance
//!    还连着一个客户端，管道名照样解析得到，此时来的客户端拿到的是**可重试的**
//!    `ERROR_PIPE_BUSY`。所以真正的窗口是「最后一个 instance 关闭 → 某次 refill 成功」：
//!    对 CLI 探测这类"连上就关"的短连接，它几乎等于整个补建重试预算；对一条正在长聊的连接，
//!    它可以是 0（那次 refill 在客户端断开之前就成功了）。
//!    ⇒ 预算按**最坏情况**（短连接）定，不能按"反正有客户端连着"来放宽。
//!
//!    两个窗口的方向是**相反**的：前者可以等（客户端会重试），后者不能（等得越久，"daemon
//!    其实在跑却被判成没在跑"的窗口越长）。预算之间的关系有单测钉着，见
//!    `crate::daemon::pipe_policy` 的 `the_two_windows_have_opposite_budget_requirements`。
//!
//!    后一个窗口是 2026-09-14 这一版才明确写下来的：在这之前，"补建失败"只被当成"错误要不要
//!    响"的问题（§2.3），没人问过它**期间客户端看到什么**——看到的是 `NotFound`，而不是
//!    `Busy`，两者对上层意味着完全不同的下一步动作。
//!
//!    ⚠️ 还有一个更早的窗口属于调用方而不是本模块：**第一个 instance 建好后、accept 循环开始
//!    前**（`bind` 到第一次 `accept` 之间，daemon 启动要做多少事这一段）。那时管道上是有
//!    instance 的（`bind` 就建了一条），客户端连得上但没人应答——它由客户端自己的"拉起 +
//!    最多重连 10 次"兜住（`daemon/client.rs::ensure_running_and_connect_with`）。
//! 3. **名字是全局命名空间的**（`\\.\pipe\...`）。所以名字里必须带上用户身份，否则同一台
//!    机器上的两个用户的 forge 会撞在同一个名字上；再加上 `first_pipe_instance(true)`，
//!    撞名会以"第二个起不来"的形式暴露，而不是两个 daemon 悄悄抢同一条管道。
//! 4. **"这次连接没成"是每条连接的事，不是 daemon 的事**。客户端连上又立刻断开（CLI 探测
//!    "daemon 在不在"就是开一下管道再关掉）、握手期间进程被杀，都会让这一条 instance 上的
//!    `ConnectNamedPipe` 以失败告终。这类失败必须在 `accept` **内部**消化掉（丢掉这条
//!    instance、补一条新的、继续等下一个客户端）：daemon 的 accept 循环对 `Err` 的处理是
//!    让**整个进程退出**（`server.rs` 的 `accept_result.context(...)?`），把"某个客户端
//!    握手中途消失"升级成"所有人的 daemon 没了"——同一个用户的下一条命令会直接失败，还会
//!    再触发一次注定失败的自动拉起。哪些错误算"这次连接没成"有明确判据，见
//!    `crate::daemon::pipe_policy::is_transient_connect_failure`（判据表住在那边，本模块只
//!    负责把真实内核返回的码接上去）。
//!
//! ## 威胁模型：同机其他用户（docs/design/34 批次 2.1）
//!
//! **结论先讲：把"同机另一个用户账户下的普通进程"当成真实威胁来防；不假装防住了管理员。**
//! 完整表格在 docs/design/34 §2.1，这里只记**与代码一一对应的那几条**，免得改这里的人
//! 只看代码、以为某条防护是多余的：
//!
//! | 威胁 | 落点 |
//! |---|---|
//! | T1 **抢注管道名** ⇒ 我们的 daemon 起不来 / 我们的 CLI 连上假 daemon | `first_pipe_instance(true)`（`bind`，占名时明确失败）+ T2 |
//! | T2 **客户端连上假 daemon**（管道名在全局命名空间里，另一个用户算得出、也建得出同名管道） | **两半**：① 连接时显式声明 SQOS = `SECURITY_IDENTIFICATION \| SECURITY_SQOS_PRESENT`，让服务端**只能识别、不能模拟**我们这个进程（[`CLIENT_QOS_IDENTIFICATION_ONLY`]，由编译期断言钉住）；② 连上之后取对端 PID、比对用户 SID，不等则拒绝这条连接（[`verify_server_is_us`]） |
//! | T3 别人连**我们的** daemon | `OwnerOnlyAcl`：`D:P(A;;GA;;;<当前用户SID>)`，不依赖默认描述符 |
//! | T4 远程（SMB）客户端 | `reject_remote_clients(true)` |
//! | T5 管理员 / LocalSystem | **不防**（可取得所有权、可读任意进程内存），有意不为它们加 ACE |
//!
//! 🔴 **T2 为什么不只是"防拒绝服务"**：假 daemon 可以对 `Stop` 回一个"已停止"，于是
//! `forge update` 以为 daemon 已停、实际真 daemon 还在跑，接着去覆盖**正在运行的**二进制——
//! 那正是批次 4 明令禁止的动作。所以 T2 的失败必须是**非 `NotFound`** 的错误（见
//! `peer_identity_rejected`），否则会被 `cli/update.rs::socket_is_gone_error` 误判成
//! "daemon 没在跑、可以换"。
//!
//! 🔴 **T2 的另一半是 SQOS，它比上面那条更容易被静默弄没**：客户端打开管道时带的
//! `SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT` 让服务端**只能识别、不能模拟**我们这个
//! 进程——即使对面是假 daemon，它拿到的也只是一个"这是 forge 进程"的判断，偷不走凭据。
//! 这组标志**由我们显式设置**（`connect` 里那处），不依赖 tokio 的默认值：`security_qos_flags()`
//! 是整体替换、且**没有 getter**，任何一次"顺手重设"都会静默把它换掉。三层防线（编译期断言 /
//! 可移植单测 / 源级守卫）与完整理由见 `crate::daemon::pipe_policy` 里 SQOS 那一节。

use std::ffi::{OsStr, c_void};
use std::os::windows::io::AsRawHandle;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::IpcEndpoint;
// 判据 / 文案 / 名字推导 / 时序常数 / 有界重试全在平台无关的 `pipe_policy` 里（见文件头
// 「这个文件里没有什么」）：那边**没有** `cfg(windows)`，所以它们的单测在任何平台上都会跑。
use crate::daemon::pipe_policy::{
    BUSY_RETRY_BUDGET, BUSY_RETRY_INTERVAL, CLIENT_QOS_IDENTIFICATION_ONLY, ERROR_PIPE_BUSY,
    REFILL_RETRY_BUDGET, REFILL_RETRY_INTERVAL, TRANSIENT_FAILURE_BACKOFF,
    bind_failure_is_name_in_use, bounded_retry, is_transient_connect_failure, name_in_use_message,
    owner_only_sddl, peer_identity_rejected, pipe_name_for, server_is_current_user,
};

// `BUSY_RETRY_BUDGET` / `BUSY_RETRY_INTERVAL` / `TRANSIENT_FAILURE_BACKOFF` /
// `REFILL_RETRY_BUDGET` / `REFILL_RETRY_INTERVAL` 都在 `pipe_policy` 里：它们的**取值理由**
// 与"它们之间必须成立的关系"是判据的一部分，而那两样东西只有放在平台无关的模块里才跑得到
// 单测（本文件在 macOS/Linux 上不参与编译）。改常数请去那边，别在这里再定义一份。

/// 服务端 accept 出来的流与客户端连出来的流——类型不同（tokio 的两套类型），但上层看到的
/// 必须是同一个 `imp::Stream`，所以在这里归一。
pub enum Stream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Server(server) => Pin::new(server).poll_read(cx, buf),
            Stream::Client(client) => Pin::new(client).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Server(server) => Pin::new(server).poll_write(cx, buf),
            Stream::Client(client) => Pin::new(client).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Server(server) => Pin::new(server).poll_flush(cx),
            Stream::Client(client) => Pin::new(client).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Server(server) => Pin::new(server).poll_shutdown(cx),
            Stream::Client(client) => Pin::new(client).poll_shutdown(cx),
        }
    }
}

/// 命名管道**不能** `into_split`（tokio 只对 `UnixStream`/`TcpStream` 提供了零锁版本），
/// 所以这里走通用的 `tokio::io::split`（内部一把 Mutex）。这条差异值得记一笔：unix 侧维持
/// `OwnedReadHalf`（无锁），windows 侧接受这把锁——管道读写各只有一个持有者，竞争面为零。
pub type ReadHalf = tokio::io::ReadHalf<Stream>;
pub type WriteHalf = tokio::io::WriteHalf<Stream>;

pub struct Listener {
    name: String,
    /// 下一个待连接的 instance。`accept` 消费它、并立刻补上一个新的。
    next: Option<NamedPipeServer>,
    /// **已经连上的客户端与"补建失败"之间的取舍**（docs/design/34 §2.3）。
    ///
    /// `accept` 在连接**已经成功**之后补下一条 instance；补建失败时**不能**直接返回 `Err`——
    /// 那会把这条已经连上的客户端一起丢掉（客户端表现为"连上了但没有任何响应"），而调用方
    /// 还会让整个 daemon 退出。所以错误记在这里、推迟到**下一次** `accept` 再处理：当前这条
    /// 客户端一定拿到它该拿的服务。
    ///
    /// ⚠️ **推迟 ≠ 立刻退出**（2026-09-14 收紧）：下一次 `accept` 会**再补一次**（有界重试），
    /// 只有这一次也失败才带着这里记下的**原始**错误退出 daemon。理由是"不因一次失败就杀
    /// daemon"——条件如果已经恢复（当时的资源紧张过去了），继续服务严格好于退出之后让同一个
    /// 用户的下一条命令去撞 flock。见 `accept` 开头那一段。
    deferred_error: Option<anyhow::Error>,
    /// 【测试注入】>0 时接下来这么多次 `refill` 直接失败（模拟"补建建不出来"）。
    ///
    /// 🔴 **为什么必须是这样一道缝，而不是"换一个非法管道名"**（第一版就是那么做的，在真机上
    /// 被证伪）：那一版把 `name` 换成 `\\.\pipe\forge-bad\name`，以为 `CreateNamedPipeW` 会拒绝
    /// 它——**真机上没有拒绝**（job 2088038：persistent 那条返回"等待"而不是 `Err`，说明 refill
    /// 其实**成功**了）。于是"注入"根本没发生，而测试失败的现象（超时）与"实现坏了"完全同形。
    /// ⇒ 注入必须是**确定性的、不依赖 Windows 命名语义**的，这道缝就是那个确定性。
    /// 它只在 `cfg(test)` 下存在，生产代码里没有这个字段。
    #[cfg(test)]
    fail_refills: u32,
}

impl Listener {
    pub async fn bind(endpoint: &IpcEndpoint) -> Result<Self> {
        let name = pipe_name(endpoint)?;
        // `first_pipe_instance(true)`：这个名字上已经有实例时直接失败（而不是默默变成
        // 第二个实例）。真正的单实例保证是调用方的 flock，这一条是补在**平台最外层**的
        // 第二道——两道都失效才会出现"两个 daemon 抢同一条管道"。
        //
        // 🔴 失败文案的判据与内容是 T1 的一部分，在 `pipe_policy` 里（那边有单测）：
        // 按 MSDN，`first_pipe_instance(true)` 撞上已存在的名字时返回 `ERROR_ACCESS_DENIED`；
        // 这个码单独看会让人以为"是权限问题"、于是去查 ACL，而真实原因通常是**名字已被占用**
        // （另一个 daemon 正在跑，或者同机另一个用户抢先建了这个名字来阻止我们启动）。
        // 原始错误码照旧带上，不吞。
        let first = create_instance(&name, true).map_err(|err| {
            if bind_failure_is_name_in_use(err.raw_os_error()) {
                anyhow!("{}", name_in_use_message(&name, err.raw_os_error().unwrap_or(0) as u32))
            } else {
                anyhow::Error::new(err).context(format!("创建命名管道 {name} 失败"))
            }
        })?;
        Ok(Self {
            name,
            next: Some(first),
            deferred_error: None,
            #[cfg(test)]
            fail_refills: 0,
        })
    }

    /// **补一条 instance**：`create_instance` + 有界重试（判据与预算在
    /// `pipe_policy::REFILL_RETRY_BUDGET`，那里同时写了"为什么这个预算必须短"）。
    ///
    /// 抽成一个方法而不是在三个调用点各写一遍，是因为三处的**失败后果不同**（有客户端要保 /
    /// 没有客户端要保 / 上一轮的失败要不要再给一次机会），但"怎么建"必须完全一样。
    /// ⚠️ 取 `&mut self` 只为 `cfg(test)` 下的注入计数（生产路径上它只是"读一眼名字"）。
    async fn refill(&mut self) -> std::io::Result<NamedPipeServer> {
        #[cfg(test)]
        if self.fail_refills > 0 {
            // 注入：**连重试的余地都不给**（"建不出来"就是建不出来），并且每次消耗一次，
            // 于是"恢复"这件事在测试里是**显式**地改回 0，而不是"等某阵资源紧张过去"。
            self.fail_refills -= 1;
            return Err(std::io::Error::other("【测试注入】补建 instance 失败"));
        }
        let name = self.name.clone();
        bounded_retry(REFILL_RETRY_BUDGET, REFILL_RETRY_INTERVAL, || {
            create_instance(&name, false)
        })
        .await
    }

    /// 等下一条连接。可以反复调用。
    ///
    /// 🔴 **这个方法只可能在"连 instance 都建不出来"时返回 `Err`**；可恢复的连接失败
    /// （客户端握手中途走掉这类）在这里面消化掉，不会冒泡给调用方。这个不变量是**有意**
    /// 做在这一层的：`run_with_paths` 对 `accept` 的 `Err` 只有一种处理——让整个 daemon
    /// 退出（`accept_result.context("accept 失败")?`），它没有更细的判据可用；而"某个
    /// 客户端连上又立刻断开"根本不该升级成"所有人的 daemon 没了"。判据见
    /// `pipe_policy::is_transient_connect_failure`，那里同时写了"认不出的错误为什么一律按
    /// 不可恢复处理"。
    ///
    /// ⚠️ **诚实边界**：这个循环本身在 Mac/Linux 上既编不出来、也造不出对应的失败注入
    /// （整块 `cfg(windows)`）。判据表与有界重试**本身**已经可移植（在 `pipe_policy` 里跑
    /// 单测），但"这个循环真的把可恢复失败吃掉了"、"补建失败真的会让客户端先被服务"只有
    /// Windows 真机上的证据——见 docs/design/34 §5.2 第 16/19 项。**别把"Mac 上全绿"读成
    /// "这条守住了"。**
    pub async fn accept(&mut self) -> Result<Stream> {
        // 上一轮"连上之后补 instance 失败"的记录：**先给它一次自救机会，再决定要不要如实
        // 上报**。这一段是"已经连上的客户端被服务了"之后 daemon 唯一能做的补救——条件如果
        // 已经恢复（当时那阵资源紧张过去了），继续服务严格好于退出：退出之后同一个用户的下
        // 一条命令要走一次注定和 flock 竞争的自动拉起。条件没恢复才回到原来的语义：带**原始**
        // 错误退出（不是静默空转，也不是换一个新的错误码）。
        //
        // ⚠️ 这条自救的窗口很短：`run_with_paths` 在把连接交给 `tokio::spawn` 之后**立刻**
        // 回到循环顶部再次 `accept`，所以"推迟到下一次 accept"实际只有微秒级——真正给出恢复
        // 时间的是 `refill` 里的 `REFILL_RETRY_BUDGET`。
        if let Some(err) = self.deferred_error.take() {
            match self.refill().await {
                Ok(next) => {
                    self.next = Some(next);
                    tracing::warn!(
                        pipe = %self.name,
                        error = %format!("{err:#}"),
                        "补建命名管道实例曾经失败，条件已恢复（daemon 继续服务，不退出）"
                    );
                }
                Err(still_failing) => {
                    tracing::warn!(
                        pipe = %self.name,
                        error = %format!("{still_failing:#}"),
                        "补建命名管道实例仍然失败，按上一次的错误退出 daemon"
                    );
                    return Err(err);
                }
            }
        }
        loop {
            // `next` 为 None 是兜底分支（理论上到不了：上面两条路径要么把它填上、要么返回
            // Err）。保留它是因为"没有 instance 却继续等"是错的——宁可在这里明确建一条，
            // 也不要在 `connect` 那一步空转。**建不出 instance 才是真正的基础设施错误**，
            // 那一刻 daemon 确实无法再服务任何人，如实返回 `Err`（带原始错误退出）。
            let server = match self.next.take() {
                Some(server) => server,
                None => self
                    .refill()
                    .await
                    .with_context(|| format!("重新创建命名管道实例 {} 失败", self.name))?,
            };
            match server.connect().await {
                Ok(()) => {
                    // 立刻补上下一个 instance——**顺序不能反**：先建新的再返回，否则直到下一次
                    // `accept` 被调用为止都没有实例可连（那个窗口比"建 instance"长得多，因为
                    // 下一次 accept 要等调用方从这条连接的处理里回到循环顶部）。
                    //
                    // 🔴 **补建失败不能把这条已经连上的客户端一起丢掉**（docs/design/34 §2.3）：
                    // 这里是 `match` 而不是 `?`。失败时把错误**推迟**到下一次 `accept`，这一次
                    // 照常把 `server` 交出去——客户端连上了就一定要被服务，"当前这单"和
                    // "错误要不要响"不该互相吃掉。
                    //
                    // ⚠️ 从这里往后，"**最后一个 instance 关闭**（当前这条客户端断开）→ 某次
                    // refill 成功"之间管道名整个不解析，客户端拿到的是 `ERROR_FILE_NOT_FOUND`
                    // （= 上层读成"daemon 没在跑"）而不是 `ERROR_PIPE_BUSY`——这正是
                    // `REFILL_RETRY_*` 必须短的原因（文件头第 2 条那张表的第二行，那里同时写了
                    // 这个时刻要说准：它对短连接几乎等于整个预算，对长连接可以是 0）。
                    match self.refill().await {
                        Ok(next) => self.next = Some(next),
                        Err(err) => {
                            self.next = None;
                            self.deferred_error = Some(
                                anyhow::Error::new(err)
                                    .context(format!("补充下一个命名管道实例 {} 失败", self.name)),
                            );
                        }
                    }
                    return Ok(Stream::Server(server));
                }
                Err(err) if is_transient_connect_failure(&err) => {
                    // 这条 instance 废了：显式丢掉它（不留到下一轮、也不试图复用它），补一条
                    // 新的继续等下一个客户端。先补新的、再限速——顺序反过来的话，那 20ms 里
                    // 管道上一个 instance 都没有（客户端的 `ERROR_PIPE_BUSY` 重试能兜住，
                    // 但没必要自己制造这个窗口）。
                    drop(server);
                    match self.refill().await {
                        Ok(next) => self.next = Some(next),
                        // 这里没有"已经连上的客户端"要保，所以直接如实失败即可（与上面那条
                        // 分支的差别只在于此）。
                        Err(err) => {
                            return Err(anyhow::Error::new(err)
                                .context(format!("补充下一个命名管道实例 {} 失败", self.name)))
                        }
                    }
                    // 如实记录，不静默吞掉：这是"某个客户端握手中途走掉"留下的**唯一**痕迹
                    // （它不以别的方式反映到任何状态里）。带上原始错误码，是为了让"现场到底
                    // 出现哪些错误码"能从日志里读出来——判据表里只列了已知的四种。
                    tracing::warn!(
                        pipe = %self.name,
                        code = ?err.raw_os_error(),
                        error = %err,
                        "客户端在建立连接期间中断，丢弃这条管道实例后继续监听"
                    );
                    tokio::time::sleep(TRANSIENT_FAILURE_BACKOFF).await;
                }
                // 认不出的错误：**不吞**，按原样升级。取舍的理由见
                // `pipe_policy::is_transient_connect_failure` 的注释。
                Err(err) => return Err(anyhow::Error::new(err).context("等待客户端连接失败")),
            }
        }
    }

    pub fn cleanup(&self) {
        // 有意为空：命名管道是内核对象，最后一个句柄关闭时消失，**不存在**"清理陈旧地址"
        // 这件事（对比 unix 侧必须 unlink socket 文件）。写成显式空函数而不是删掉调用点，
        // 是为了让"两个平台的 cleanup 语义不同"这件事在代码里可见。
    }
}

// `is_transient_connect_failure`（可恢复判据表）已搬到 `pipe_policy`：它只比对原始错误码，
// 不需要 Windows API，搬出去之后本仓库的 Linux/macOS CI 才跑得到它（这张表判错的后果是
// "某个客户端连上就断 ⇒ daemon 退出"，而这条路径在 Mac 上编不出来、也造不出失败注入）。

/// 按名字建一个管道实例，安全描述符是**只允许当前用户**。
fn create_instance(name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut acl = OwnerOnlyAcl::new()
        .map_err(|err| std::io::Error::other(format!("构造管道安全描述符失败: {err:#}")))?;
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first);
    // 只接受本机连接：命名管道支持跨机器（SMB），而 forge 的 daemon 只在同一台机器上被
    // 自己的 CLI 调用。关掉远程客户端是"最小暴露面"这条的落点，不依赖 ACL 单独扛。
    options.reject_remote_clients(true);
    // SAFETY：`attrs_ptr()` 指向的 `SECURITY_ATTRIBUTES` 在本调用期间一直有效（`acl` 是
    // 本函数栈上的局部量，没有任何路径会在调用前移动它），且它的 `lpSecurityDescriptor`
    // 指向同一结构里持有的、由 LocalAlloc 分配的 SECURITY_DESCRIPTOR。`CreateNamedPipeW`
    // 只在调用期间读这份描述符，不接管所有权——所以调用之后由 `OwnerOnlyAcl::drop` 释放是
    // 正确的（这也是 Windows 文档里 `SECURITY_ATTRIBUTES` 的既有契约）。
    unsafe { options.create_with_security_attributes_raw(OsStr::new(name), acl.attrs_ptr()) }
}

pub async fn connect(endpoint: &IpcEndpoint) -> std::io::Result<Stream> {
    let name = pipe_name(endpoint).map_err(|err| std::io::Error::other(format!("{err:#}")))?;
    let deadline = Instant::now() + BUSY_RETRY_BUDGET;
    // 🔴 **显式设置 SQOS，不依赖 `ClientOptions::new()` 的默认值**（T2 的**前半**）。
    //
    // 那组标志决定**服务端能把我们模拟（impersonate）到什么程度**：默认的
    // `SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT` 让对面只能"识别"我们这个进程、
    // 拿不到可用凭据——这是即使对面是攻击者建的假 daemon 也偷不走我们凭据的那一层。
    //
    // 为什么要显式写（细节与三层防线见 `pipe_policy` 里 SQOS 那一节）：`security_qos_flags()`
    // 是**整体替换**，而且**没有任何 getter**（读不到自己设了什么）；写在这里的常量由
    // 编译期断言钉着"必须只识别、不模拟"，另有一条源级守卫要求**别处也不许**用别的值再设一次。
    // ⚠️ **不要**去掉这一行"反正默认值一样"：那样防护就变成了依赖 tokio 的默认值，而默认值
    // 是别人家的东西，改了这边一声都不会响。
    let mut options = ClientOptions::new();
    options.security_qos_flags(CLIENT_QOS_IDENTIFICATION_ONLY);
    loop {
        // `ClientOptions::open` 是**同步**的（tokio 的文档明确要求调用方自己处理
        // `ERROR_PIPE_BUSY` 的重试——它不内建等待），所以这里的重试不是"给一个已经会等的
        // API 加保险"，而是这条路径唯一的重试来源。
        match options.open(OsStr::new(&name)) {
            Ok(client) => {
                // 🔴 **连上了不等于连对了人**（威胁模型 T2）：管道名在全局命名空间里，同机
                // 另一个用户算得出这个名字、也建得出同名管道。校验在**返回之前**做，失败就
                // 把这条连接丢掉——绝不把它交给上层。理由与代价见 `verify_server_is_us`。
                verify_server_is_us(client.as_raw_handle() as HANDLE)
                    .map_err(|err| peer_identity_rejected(&name, &err))?;
                return Ok(Stream::Client(client));
            }
            // 见文件头第 2 条：`ERROR_PIPE_BUSY` 是"对面正在换 instance"这个正常瞬间，
            // 不是"对面不在跑"。不重试的话，一个完全健康的 daemon 会在极窄的窗口里表现为
            // "连不上"——而"连不上"在 `cli/update.rs` 里意味着"daemon 没在跑，可以换二进制"，
            // 那是**错误的下一步动作**（同族判断见 `socket_is_gone_error` 的文档注释）。
            Err(err)
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                tokio::time::sleep(BUSY_RETRY_INTERVAL).await;
            }
            Err(err) => return Err(err),
        }
    }
}

// `peer_identity_rejected`（T2 的错误构造）也已搬到 `pipe_policy`：它是"错误 kind 必须是
// 非 NotFound"这条防护的落点，而那条判据可以、也应该在**任何平台**上被单测钉住。

/// 校验刚连上的这条管道**对面跑的是当前用户**（威胁模型 T2，docs/design/34 §2.1）。
///
/// 做法是标准的三步：`GetNamedPipeServerProcessId` 拿对端 PID → `OpenProcess`（只要
/// `PROCESS_QUERY_LIMITED_INFORMATION`，不要求更高权限，也能对更高完整性级别的进程成功）
/// → 读该进程 token 的用户 SID，与自己的比。
///
/// ⚠️ **这挡的是"同机另一个用户冒充我们的 daemon"，挡不住管理员/LocalSystem**（它们可以
/// 在被我们查询之后再改变行为、也可以直接读我们的内存）——威胁模型 T5 明确不在范围内。
///
/// ⚠️ **比的是用户 SID，不是"提升与否"**——这是最容易误伤的一格：daemon 以管理员身份启动
/// （UAC 提升）时，token 的**用户 SID 不变**，变的只是完整性级别与组；非提升的 CLI 连它
/// **必须放行**。`PROCESS_QUERY_LIMITED_INFORMATION` + `OpenProcessToken(TOKEN_QUERY)` 这
/// 组合正是为此设计的（低完整性进程也能查同用户的高完整性进程），不会因为提升就失败。
/// 真正会（正确地）被拒的是"另一个用户账户跑起来的进程"，包括 `runas` 出来的 daemon。
///
/// ⚠️ **"相等才放行"这一条判断本身在 `pipe_policy::server_is_current_user` 里**（那边有
/// 单测：同用户放行 / 另一个用户拒绝 / 读不出 SID 一律拒绝）。本函数只负责把真实的 Win32
/// 调用接到那个判据上——因为**这个文件在 macOS/Linux 上不参与编译**，判据写在这里等于
/// 本仓库的 CI 永远看不到它。
///
/// ⚠️ **诚实边界**：整块是 `cfg(windows)`，在 macOS/Linux 上只有类型检查；这条防护"真的
/// 拦住了冒充"只有 Windows 真机上的证据——见 docs/design/34 §5.2 第 20 项（要能指出哪条
/// 分支被走到过，而不是"daemon 还活着"）。
fn verify_server_is_us(pipe: HANDLE) -> Result<(), String> {
    // SAFETY：整块是"拿句柄 → 查询 → 逐个释放"的固定套路。每个句柄都恰好在一条路径上被
    // 关闭：`process` 在拿到 `token` 之后由内层闭包负责关，`token` 在内层闭包结束时关。
    // `GetNamedPipeServerProcessId` 只写 `pid`（栈上 u32），不接管任何所有权。
    unsafe {
        let mut pid: u32 = 0;
        if GetNamedPipeServerProcessId(pipe, &mut pid) == 0 {
            return Err(format!("GetNamedPipeServerProcessId 失败: {}", std::io::Error::last_os_error()));
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Err(format!(
                "OpenProcess(pid={pid}) 失败: {}——拿不到对端进程就无从判断它是谁，按拒绝处理",
                std::io::Error::last_os_error()
            ));
        }
        let result = (|| -> Result<String, String> {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return Err(format!(
                    "OpenProcessToken(pid={pid}) 失败: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let sid = user_sid_string_of(token).map_err(|err| format!("{err:#}"));
            CloseHandle(token);
            sid
        })();
        CloseHandle(process);

        let server_sid = result?;
        let our_sid =
            current_user_sid_string().map_err(|err| format!("读不到当前用户 SID: {err:#}"))?;
        if !server_is_current_user(&server_sid, &our_sid) {
            return Err(format!("对端进程 pid={pid} 的用户是 {server_sid}，当前用户是 {our_sid}"));
        }
        Ok(())
    }
}

pub fn into_split(stream: Stream) -> (ReadHalf, WriteHalf) {
    tokio::io::split(stream)
}

pub fn display(endpoint: &IpcEndpoint) -> String {
    match pipe_name(endpoint) {
        Ok(name) => name,
        // 拿不到当前用户 SID 时也要能打印日志（`display` 的调用点全在错误路径上，那里
        // 再抛一个错误只会把原始错误吃掉）。如实说明"推导失败"，不假装它是个名字。
        Err(_) => format!(
            "{}（管道名推导失败：读不到当前用户 SID）",
            endpoint.identity().display()
        ),
    }
}

/// 由 identity + 当前用户 SID 派生出管道全名。
///
/// 推导本身（含"为什么用 SID 而不是 `USERNAME`"、"为什么必须跨 Rust 版本稳定所以用
/// `to_string_lossy()`"）在 `pipe_policy::pipe_name_for` 里——那里有单测，包括**同一台机器
/// 上两个用户必须得到两个名字**这一半（写在这里的话，只能用真实当前 SID，永远测不出
/// "SID 参与了推导"）。本函数只负责把"当前用户的 SID"读出来接上去。
pub fn pipe_name(endpoint: &IpcEndpoint) -> Result<String> {
    let sid = current_user_sid_string()?;
    Ok(pipe_name_for(&sid, endpoint.identity().as_os_str()))
}

/// 当前进程用户的 SID 字符串，形如 `S-1-5-21-...`。
fn current_user_sid_string() -> Result<String> {
    // SAFETY：拿当前进程的 token、用完关掉。`GetCurrentProcess()` 返回的是伪句柄，**不需要**
    // （也不该）关闭；这里关的只有 `OpenProcessToken` 打开的那个。
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(anyhow!(
                "OpenProcessToken 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let result = user_sid_string_of(token);
        CloseHandle(token);
        result
    }
}

/// 从**已经打开的** token 里读出用户 SID 字符串。
///
/// 抽出来是为了让"判断某个进程是不是当前用户"能复用同一条路径：客户端校验管道对端
/// （[`verify_server_is_us`]）拿到的是**对端进程**的 token，而不是当前进程的。
/// **调用方负责关闭 `token`**（本函数只读，不接管所有权）。
fn user_sid_string_of(token: HANDLE) -> Result<String> {
    // SAFETY：`token` 由调用方保证是已打开且在我们使用期间有效的 token 句柄；下面的
    // "查长度 → 分配 → 再查"是 `GetTokenInformation` 的固定两段式，`token_info` 在
    // `sid_ptr` 用完之前一直存活（两次调用之间没有任何东西移动它）。
    unsafe {
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return Err(anyhow!(
                "GetTokenInformation(TokenUser) 查询长度失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut token_info = vec![0u8; needed as usize];
        if GetTokenInformation(
            token,
            TokenUser,
            token_info.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        ) == 0
        {
            return Err(anyhow!(
                "GetTokenInformation(TokenUser) 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let user = &*(token_info.as_ptr() as *const TOKEN_USER);
        let mut sid_str: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_str) == 0 {
            return Err(anyhow!(
                "ConvertSidToStringSidW 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut len = 0usize;
        while *sid_str.add(len) != 0 {
            len += 1;
        }
        let owned = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str, len));
        LocalFree(sid_str as *mut c_void);
        Ok(owned)
    }
}

/// 只允许当前用户访问的管道安全描述符（T3）。
///
/// SDDL 串本身（`D:P(A;;GA;;;<SID>)`）与"为什么必须是**受保护**的 DACL、为什么有意**不**为
/// LocalSystem/Administrators 加 ACE"都在 `pipe_policy::owner_only_sddl` 里——那边有单测
/// 逐字钉住那个形状，并显式断言串里不出现任何一个众所周知名（`WD`/`AN`/`AU`/…）。本结构只
/// 负责把它交给 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 并管理生命周期。
struct OwnerOnlyAcl {
    /// `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的描述符，Drop 时 `LocalFree`。
    sd: *mut c_void,
    attrs: SECURITY_ATTRIBUTES,
}

impl OwnerOnlyAcl {
    fn new() -> Result<Self> {
        let sid = current_user_sid_string()?;
        let sddl: Vec<u16> = owner_only_sddl(&sid)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut sd: *mut c_void = std::ptr::null_mut();
        // SAFETY：sddl 是合法的、以 NUL 结尾的 UTF-16 串；sd 是出参。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(anyhow!(
                "从 SDDL 构造安全描述符失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            sd,
            attrs: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            },
        })
    }

    /// 给 `ServerOptions::create_with_security_attributes_raw` 用的裸指针。
    ///
    /// ⚠️ 调用方必须保证在此指针被消费之前**不要移动这个结构体**（`SECURITY_ATTRIBUTES`
    /// 里存的是指向自己 `sd` 字段的裸指针，结构体一移动它就指向旧地址）。所有调用点都是
    /// "栈上建 → 立刻用"，见 `create_instance`。
    fn attrs_ptr(&mut self) -> *mut c_void {
        &mut self.attrs as *mut SECURITY_ATTRIBUTES as *mut c_void
    }
}

impl Drop for OwnerOnlyAcl {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            // SAFETY：sd 由 LocalAlloc 家族的 API 分配（ConvertStringSecurityDescriptorTo-
            // SecurityDescriptorW 的契约），必须用 LocalFree 归还。
            unsafe { LocalFree(self.sd) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // ⚠️ **这里剩下的用例都必须跑在 Windows 上**：要么碰真实的 Win32 API（建管道 / ACL /
    // 对端进程查询），要么断言的是 **std 对 Win32 错误码的映射**。凡是"输入 → 输出"就能判定
    // 的判据、文案、名字推导、时序常数、有界重试，都已经搬到 `crate::daemon::pipe_policy`
    // ——那边没有 `cfg(windows)`，所以在 macOS/Linux 上也会跑（本文件在那里不参与编译）。
    //
    // ⇒ 想知道"某条判据本仓库的 CI 到底测没测到"，看它住在哪个文件就够了。
    // 🔴 **本文件里的用例在 Windows 上真跑过之前不算证据**（docs/design/34 §5.2）。

    /// 🔴 **硬编码的 Win32 错误码必须与 `windows_sys` 的常量逐项相等。**
    ///
    /// `pipe_policy` 里那些码是字面量（`windows-sys` 只在 `cfg(windows)` 上是依赖，那边用不了），
    /// 而抄错一个数字的后果**不响**：判据表恒不命中（可恢复失败被当成致命 ⇒ 一个连上就断的
    /// 客户端让 daemon 退出）或恒命中（真实故障被静默降级成"再试一条 instance"）都不会报错，
    /// 只会让行为悄悄变。这条断言是那个错误的唯一防线，而且只有在 Windows 上才跑得起来。
    #[test]
    fn the_hardcoded_win32_codes_match_windows_sys() {
        use crate::daemon::pipe_policy as p;
        use windows_sys::Win32::Foundation as f;

        assert_eq!(p::ERROR_FILE_NOT_FOUND, f::ERROR_FILE_NOT_FOUND, "ERROR_FILE_NOT_FOUND");
        assert_eq!(p::ERROR_ACCESS_DENIED, f::ERROR_ACCESS_DENIED, "ERROR_ACCESS_DENIED");
        assert_eq!(p::ERROR_BROKEN_PIPE, f::ERROR_BROKEN_PIPE, "ERROR_BROKEN_PIPE");
        assert_eq!(p::ERROR_PIPE_BUSY, f::ERROR_PIPE_BUSY, "ERROR_PIPE_BUSY");
        assert_eq!(p::ERROR_NO_DATA, f::ERROR_NO_DATA, "ERROR_NO_DATA");
        assert_eq!(
            p::ERROR_PIPE_NOT_CONNECTED,
            f::ERROR_PIPE_NOT_CONNECTED,
            "ERROR_PIPE_NOT_CONNECTED"
        );
        assert_eq!(
            p::ERROR_OPERATION_ABORTED,
            f::ERROR_OPERATION_ABORTED,
            "ERROR_OPERATION_ABORTED"
        );
    }

    /// 同一件事的另一半：**客户端 SQOS 那两个常量**也必须与微软的绑定逐项相等。
    ///
    /// 这一对数字比上面那七个更要紧：它们决定**服务端能不能模拟我们这个进程**（T2 前半），
    /// 而抄错的后果完全静默——管道照连、命令照跑、`forge daemon status` 照常应答，只是"假 daemon
    /// 拿不到我们凭据"这层没了。生产代码用的是 `pipe_policy` 里我们自己声明的常量（不依赖 tokio
    /// 的默认值，理由见 `connect` 的注释），所以这两个字面量必须在这里被钉住。
    #[test]
    fn the_client_qos_flags_match_windows_sys() {
        use crate::daemon::pipe_policy as p;
        use windows_sys::Win32::Storage::FileSystem as f;

        assert_eq!(
            p::SECURITY_IDENTIFICATION, f::SECURITY_IDENTIFICATION,
            "SECURITY_IDENTIFICATION 抄错 ⇒ 级别位指向别的模拟级别（可能是「允许模拟」）"
        );
        assert_eq!(
            p::SECURITY_SQOS_PRESENT, f::SECURITY_SQOS_PRESENT,
            "SECURITY_SQOS_PRESENT 抄错 ⇒ 级别位被内核忽略、退回默认的「允许模拟」"
        );
        assert_eq!(
            p::CLIENT_QOS_IDENTIFICATION_ONLY,
            f::SECURITY_IDENTIFICATION | f::SECURITY_SQOS_PRESENT,
            "我们实际传给 tokio 的那组标志必须等于「只识别 + SQOS 在场」"
        );
    }

    /// 安全描述符真的被造出来了（不是 null），并且结构体里的指针确实指向它。
    #[test]
    fn owner_only_acl_builds_a_real_descriptor() {
        let mut acl = OwnerOnlyAcl::new().expect("应能构造只允许当前用户的安全描述符");
        assert!(!acl.sd.is_null());
        assert_eq!(acl.attrs.lpSecurityDescriptor, acl.sd);
        assert_eq!(
            acl.attrs.bInheritHandle, 0,
            "管道句柄不该被继承（否则子进程会自带一条通往 daemon 的连接）"
        );
        assert_eq!(
            acl.attrs.nLength as usize,
            std::mem::size_of::<SECURITY_ATTRIBUTES>()
        );
        assert!(!acl.attrs_ptr().is_null());
    }

    /// §2.4 三类失败必须**互不混淆**：上层对它们的下一步动作不同（自动拉起 / 重试 / 中止）。
    /// 这条测的是 **std 把 Win32 错误码映射成什么 `ErrorKind`**——`cli/update.rs` 的
    /// `socket_is_gone_error` 正是靠 `NotFound` 判断"daemon 没在跑、可以换二进制"。
    ///
    /// 🔴 **它必须留在这里，不能搬去 `pipe_policy`**：`ErrorKind` 的映射是**平台相关**的，
    /// 在 macOS/Linux 上 `from_raw_os_error(2)` 是 `ENOENT`（恰好也映射成 `NotFound`），
    /// 于是同一条断言会**因为另一个原因**变绿——那是一条假绿，比没有这条测试更糟
    /// （`docs/testing/09` §74：实验条件与生产条件不是一回事）。
    /// "三类的**原始码**互不相同"那一半是可以移植的，在 `pipe_policy` 里。
    #[test]
    fn connect_failures_stay_distinguishable_for_callers() {
        use std::io::ErrorKind;
        use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

        let not_running = std::io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND as i32);
        assert_eq!(
            not_running.kind(),
            ErrorKind::NotFound,
            "「对面没在跑」必须是 NotFound——上层（自动拉起、`forge update` 换二进制）靠它决定下一步动作"
        );

        let busy = std::io::Error::from_raw_os_error(ERROR_PIPE_BUSY as i32);
        assert_ne!(
            busy.kind(),
            ErrorKind::NotFound,
            "「对面在换 instance」不许被当成没在跑——那会让 `forge update` 去覆盖一个正在被使用的二进制"
        );
    }

    /// T1：同名管道上第二次 `bind` 必须**明确失败**，且文案要说清两种成因（另一个 daemon /
    /// 被别的用户抢注）——只说 `ERROR_ACCESS_DENIED` 会把人送去查 ACL，而真实原因通常是占名。
    ///
    /// 文案的逐字内容由 `pipe_policy::the_name_in_use_message_is_actionable` 钉着；这条验的是
    /// **它真的接到了真实失败上**（`bind_failure_is_name_in_use` 认得出 MSDN 说的那个码）。
    #[tokio::test]
    async fn a_second_listener_on_the_same_name_fails_with_an_explicit_message() {
        let endpoint = IpcEndpoint::from_identity(std::path::PathBuf::from(r"C:\Users\me\.forge\squat.sock"));
        let _first = Listener::bind(&endpoint).await.expect("第一条必须建得起来");

        let err = match Listener::bind(&endpoint).await {
            Ok(_) => panic!("同名第二条必须失败，不能悄悄变成第二个实例"),
            Err(err) => err,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("已经有实例"), "要说明是占名，而不是含糊的权限错误: {msg}");
        assert!(msg.contains("另一个用户"), "要写清「被同机其他用户抢注」这个成因（威胁模型 T1）: {msg}");
        assert!(msg.contains("raw="), "原始错误码要带上，便于现场补充判据: {msg}");
    }

    /// 🔴 **SQOS 那一半防护的"真的生效了"探针**：客户端以 `SECURITY_IDENTIFICATION` 连上之后，
    /// **服务端必须无法模拟（impersonate）这个客户端**。
    ///
    /// 为什么非要这一条：上面那些断言（编译期断言、常量与 `windows_sys` 的比对、源级守卫）全都
    /// 只证明"我们**打算**传那组标志"，**没有一条证明内核真的按它办了**——而"防护丢了"和
    /// "防护在"在别的读数上完全同形（管道照样连得上、命令照样跑得通）。
    /// 这里让服务端**真去模拟一次**：成了 ⇒ 标志没生效（或被人换掉了），测试红。
    ///
    /// 🔴 **真机证据（job 2087973，2026-09-14）把这条的判据纠正了一次**：
    /// `ImpersonateNamedPipeClient` 在这种情形下**会成功返回**（第一版断言"必须失败"⇒ 真机上
    /// `left=1 / right=0` 当场红）。⇒ **API 的成功/失败不是安全判据**。真正的判据是**拿到手的那张
    /// 模拟令牌的级别**：客户端声明了 `SECURITY_IDENTIFICATION` ⇒ 服务端拿到的令牌只能是
    /// `SecurityIdentification`（= 1，只识别），**不能以客户端的授权级别行动**。
    /// 所以这里：先模拟，再用 `OpenThreadToken` + `GetTokenInformation(TokenImpersonationLevel)`
    /// 把级别读回来比，最后 `RevertToSelf` 还原线程状态。
    ///
    /// ⚠️ **本测试在 job 2087973 上真跑过**：改判据之前它红（API 成功），改之后按下面的断言走。
    #[tokio::test]
    async fn the_server_cannot_act_at_the_clients_authorization_level() {
        use windows_sys::Win32::Security::{RevertToSelf, SecurityIdentification};
        use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;

        let endpoint = IpcEndpoint::from_identity(std::path::PathBuf::from(r"C:\Users\me\.forge\qos.sock"));
        let mut listener = Listener::bind(&endpoint).await.expect("bind");
        // 客户端必须**一直连着**（它一断，管道上就没有可以模拟的对象了）。
        let client = connect(&endpoint).await.expect("客户端必须连上（它带的就是我们那组 SQOS）");
        let server = listener.accept().await.expect("accept");
        let Stream::Server(pipe) = &server else {
            panic!("服务端这一侧必须是 Server 变体");
        };

        // SAFETY：句柄来自刚好 accept 出来的那条已连接实例，在本次调用期间一直有效。
        let impersonated = unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle() as HANDLE) };
        // 成功之后线程处在模拟态 ⇒ 必须读级别、并还原（不还原会污染这个 runtime 线程，
        // 后面跑在这条线程上的测试会继承一个模拟上下文）。
        let level = if impersonated != 0 {
            // SAFETY：上面那次调用成功，线程现在持有模拟令牌。
            let l = thread_impersonation_level();
            // SAFETY：与上一次成功的模拟配对。
            unsafe { RevertToSelf() };
            l
        } else {
            None
        };

        assert_ne!(
            impersonated, 0,
            "前置：按真机实测（job 2087973）这一步**会成功**。失败在这里说明前提变了——\n               那也不代表防护没了（拿不到模拟上下文同样不能行动），但**必须改这条测试的判据**，\n               不能就这么让它绿过去（那正是「没跑到」与「验过了」同形）。"
        );
        assert_eq!(
            level,
            Some(SecurityIdentification),
            "🔴 **这才是安全判据**：客户端声明了 SECURITY_IDENTIFICATION ⇒ 服务端拿到的那张模拟令牌\n               级别必须是 SecurityIdentification(=1，只识别)，**不能**是 SecurityImpersonation(=2) /\n               SecurityDelegation(=3)——那两个级别意味着服务端能**以客户端的授权行动**。\n               拿到 None 说明连令牌都打不开（不能行动，安全），但它与「级别正确」是两件事，\n               所以这条断言只接受级别正确；要区分请把 None 的情形单独报出来。\n               红在这里 ⇒ 检查 `CLIENT_QOS_IDENTIFICATION_ONLY` 与 `connect` 里那次设置。"
        );
        drop(client);
    }

    /// 读当前线程的模拟级别（`TokenImpersonationLevel`）。**调用方负责 `RevertToSelf`。**
    ///
    /// 线程没处在模拟态时返回 `None`（`OpenThreadToken` 会以 `ERROR_NO_TOKEN` 失败）——
    /// 那是"拿不到令牌"，与"级别正确"是两件事，调用方必须分开处理。
    ///
    /// ⚠️ 写成**安全 fn** 而不是 `unsafe fn`：edition 2024 下 `unsafe fn` 体内仍要显式
    /// `unsafe {}` 块（`unsafe_op_in_unsafe_fn` 是 error），既然只有一个块，那不如把它放在里面、
    /// 让 SAFETY 注释紧贴它要辩护的那几行。
    fn thread_impersonation_level() -> Option<i32> {
        use windows_sys::Win32::Security::{
            GetTokenInformation, SECURITY_IMPERSONATION_LEVEL, TOKEN_QUERY, TokenImpersonationLevel,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

        // SAFETY：三条都是"拿句柄 → 查询 → 关闭"的固定套路，句柄恰好在一条路径上关闭。
        // `GetCurrentThread()` 返回的是**伪句柄**（不需要也不该关闭），这里关的只有
        // `OpenThreadToken` 打开的那个。只读，不改变线程状态。
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            // `openasself = 0`（FALSE）。线程不在模拟态时这里失败 ⇒ None。
            if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 0, &mut token) == 0 {
                return None;
            }
            let mut level: SECURITY_IMPERSONATION_LEVEL = 0;
            let mut returned = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenImpersonationLevel,
                &mut level as *mut SECURITY_IMPERSONATION_LEVEL as *mut c_void,
                std::mem::size_of::<SECURITY_IMPERSONATION_LEVEL>() as u32,
                &mut returned,
            );
            CloseHandle(token);
            if ok == 0 { None } else { Some(level) }
        }
    }

    /// T2 的正对照：**本进程**建的管道必须通过对端校验（否则这条防护会把正常路径也拦掉，
    /// 那是比不防更糟的形态）。它跑不起来就说明校验逻辑本身有问题。
    #[tokio::test]
    async fn a_pipe_created_by_this_user_passes_the_peer_check() {
        let endpoint = IpcEndpoint::from_identity(std::path::PathBuf::from(r"C:\Users\me\.forge\peer-ok.sock"));
        let mut listener = Listener::bind(&endpoint).await.expect("bind");
        let accepted = tokio::spawn(async move { listener.accept().await.map(|_| ()) });

        let stream = connect(&endpoint).await.expect("自己进程建的管道必须通过对端校验");
        drop(stream);
        accepted.await.expect("accept 任务不应 panic").expect("accept 应成功");
    }

    /// 显式连一个客户端并**握住**它：`accept()` 只有在"已经有一个连接在等着"时才会立刻返回，
    /// 所以测试必须自己确定地把这个条件造出来，而不是挂一个环境里的后台敲门任务。
    ///
    /// 🔴 **真机教了三次**（job 2087973 / 2088024 / 2088038，2026-09-14）：
    /// ① "连上就立刻丢" ⇒ 服务端把每次连接都判成"客户端走掉了" ⇒ 超时；
    /// ② 改成后台敲门任务 ⇒ "谁在什么时候连上"成了**竞态**，竞态的表现（超时）与"实现坏了"同形；
    /// ③ **注入机制本身是坏的**：靠"非法管道名"让补建失败，而真 Windows 上 `CreateNamedPipeW`
    ///    **没有拒绝那个名字** ⇒ refill 其实成功了 ⇒ 测试失败的现象与"实现坏了"同形。
    /// ⇒ 现在客户端由测试显式连、注入走 [`Listener::fail_refills`]（确定性，不依赖任何命名语义）。
    async fn connect_holding(endpoint: &IpcEndpoint) -> Stream {
        // 客户端可以在服务端调 `ConnectNamedPipe` **之前**就连接成功（内核让服务端那次调用直接
        // 拿到 `ERROR_PIPE_CONNECTED`，tokio 把它当成就绪）⇒ 先连、后 accept 是确定性的。
        connect(endpoint).await.expect("客户端必须连上（这一步失败说明实例不存在）")
    }

    /// §2.3 的核心不变量的**真实注入**：连接已经成功、但补下一条 instance 失败时，
    /// **当前这条客户端必须照常被服务**（`accept` 返回 `Ok`），错误推迟到下一次处理。
    ///
    /// 注入：`fail_refills`（见该字段的文档——**不要**再靠"非法管道名"，那条路在真机上不成立）。
    ///
    /// ⚠️ **第二条 accept 的期望**：条件是"**一直失败**" ⇒ 它必须**给出结论**（带可诊断信息的
    /// `Err`），**不是**回去等客户端——"已如实上报"与"在正常等待"是两件事。
    #[tokio::test]
    async fn a_refill_failure_after_a_successful_connect_still_serves_that_client() {
        let endpoint = IpcEndpoint::from_identity(std::path::PathBuf::from(r"C:\Users\me\.forge\refill.sock"));
        let mut listener = Listener::bind(&endpoint).await.expect("bind");
        // 先让客户端连上（bind 建的那条实例还在），再把补建**确定性地**打成失败。
        let client = connect_holding(&endpoint).await;
        listener.fail_refills = u32::MAX;

        let served = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("补建失败期间 accept 不该挂住")
            .expect("补建失败绝不能把这条已经连上的客户端一起丢掉（否则客户端表现为「连上了但没有任何响应」）");
        drop(served);
        drop(client);

        let err = match tokio::time::timeout(Duration::from_secs(10), listener.accept()).await {
            Ok(Ok(_)) => panic!("补建一直失败（条件没有恢复）⇒ 必须如实上报，不能静默空转"),
            Ok(Err(err)) => err,
            Err(_) => panic!(
                "条件是「补建一直失败」⇒ 这一次 accept 必须给出结论（带诊断信息的 Err），\
                 而不是回到「等客户端」——那说明补建失败的结论没有被上报"
            ),
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("补充下一个命名管道实例"), "上报的要是补建失败这件事本身: {msg}");
    }

    /// §2.3 + 「不因一次失败杀 daemon」：补建失败被推迟之后，**条件恢复** ⇒ 下一次 `accept`
    /// 必须继续服务，而不是带着上一轮的错误让 daemon 退出。
    ///
    /// 🔴 **这里的期望必须与"正常等待"分开**（真机 job 2088024/2088038 的 failure text）：恢复之后
    /// 管道上**没有**实例，所以 `accept` 会先自救补建、然后**阻塞等客户端**——"等"是**正确**行为，
    /// 不是失败。⇒ 测试必须**显式**把第二个客户端连上来，再去断言 `accept` 返回了 `Ok`。
    #[tokio::test]
    async fn a_refill_failure_that_clears_before_the_next_accept_does_not_kill_the_daemon() {
        let endpoint = IpcEndpoint::from_identity(std::path::PathBuf::from(r"C:\Users\me\.forge\refill-heal.sock"));
        let mut listener = Listener::bind(&endpoint).await.expect("bind");
        let first = connect_holding(&endpoint).await;
        listener.fail_refills = u32::MAX;

        let served = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("第一次 accept 不该挂住")
            .expect("这条已经连上的客户端必须被服务");
        drop(served);
        drop(first);

        // **条件恢复**：显式改回 0（不是"等它自己好"——注入是确定的，恢复也必须是确定的）。
        listener.fail_refills = 0;

        // 这次 accept 会先自救补建、**再等客户端**（"等"是正确行为）⇒ 把 listener 交给任务，
        // 由测试自己把第二个客户端连上来。
        let accept_task = tokio::spawn(async move { listener.accept().await });

        // **显式**连第二个客户端：有界重试，连不上时报出尝试次数——"第二客户端连不上"与
        // "accept 没被叫醒"是两件事，不能混成同一句超时。
        let mut attempts = 0u32;
        let second = loop {
            attempts += 1;
            if let Ok(stream) = connect(&endpoint).await {
                break stream;
            }
            assert!(
                attempts < 300,
                "第二客户端连不上（试了 {attempts} 次 × 10ms）⇒ 补建**没有**真的恢复，\
                 而不是 accept 的问题——先查这一侧"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        let served_second = tokio::time::timeout(Duration::from_secs(10), accept_task)
            .await
            .expect("accept 不该挂住：条件已恢复，且第二客户端已经在连")
            .expect("accept 任务不应 panic")
            .expect("补建条件已恢复 ⇒ 必须继续服务，不许拿上一轮的错误让 daemon 退出");
        drop(served_second);
        drop(second);
    }
}
