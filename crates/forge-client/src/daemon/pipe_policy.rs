//! 命名管道传输层里**与平台 API 无关**的那一半：判据表、文案、名字推导、时序常数。
//!
//! ## 为什么单独一个文件（而不是留在 `windows_transport.rs` 里）
//!
//! `windows_transport.rs` 整块是 `#[cfg(windows)]`，在 macOS/Linux 上**一行都不参与编译**
//! ⇒ 它里面的单测在本仓库现有 CI（Linux + macOS）上一次都不会被执行，而"这些 Windows-only
//! 用例到底测没测东西"恰恰是本仓库**没有被回答过**的问题（docs/design/34 批次 5 前置）。
//!
//! 所以这里把"输入 → 输出"能判定的那一半抽出来：
//!
//! - **判据**：哪些 Win32 错误码算「对面不在了」（可恢复）、哪些算「占名」（T1）、
//!   对端 SID 相等意味着什么（T2）；
//! - **文案**：T1 占名、T2 冒充的诊断信息；
//! - **推导**：管道名 = f(用户 SID, identity)；
//! - **时序常数**与它们之间必须成立的关系。
//!
//! 这些都不需要 Windows API，只需要"你给我这些值、我给你这个结论"。抽出来之后它们在**任何
//! 平台**上都能跑单测（本文件末尾的 `tests`），Windows 侧只是把这些决策接到真实的 API
//! 返回值上（`windows_transport.rs`）。
//!
//! ⚠️ **这不改变"真机语义还没验"这个事实**：`CreateNamedPipeW` / `GetNamedPipeServerProcessId`
//! 是否真的按这里假设的方式返回，只有 docs/design/34 §5.2 的真机项能回答。别把"Mac 上全绿"
//! 读成"这几条守住了"。
//!
//! 🔴 **Win32 错误码在这里是硬编码字面量**，因为 `windows-sys` 只在 `cfg(windows)` 上是依赖
//! （见 `crates/forge-client/Cargo.toml` 的 `[target.'cfg(windows)'.dependencies]`）。为了不让
//! "抄错一个数字"变成静默失效（判据表恒不命中、恒命中都是不响的），`windows_transport.rs`
//! 末尾有一条 `cfg(windows)` 测试，逐项与 `windows_sys` 的常量比对——数字抄错时它在 Windows
//! 上当场变红。

use std::ffi::OsStr;
use std::time::Duration;

use sha2::{Digest, Sha256};

// ── 客户端 SQOS（T2 的**前半**：不许服务端模拟我们）──────────────────────────────
//
// 背景（不写在这里的话，下一个人会以为"看着像默认值就可以删"）：命名管道的**客户端**打开管道
// 时会带一组 SQOS 标志，它决定**服务端能把我们模拟到什么程度**。tokio 的
// `ClientOptions::new()` 默认给的是 `SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT`
// （tokio 1.53.1 `net/windows/named_pipe.rs:2398`），含义是"服务端**只能识别**我们这个进程、
// **不能**模拟（impersonate）"——这正是 T2 防护的一半：即使对面是攻击者建的假 daemon，它也
// 拿不到我们的凭据。
//
// 🔴 **但那个默认值是"别人家的默认值"**，两件事会静默把它弄没：
//   1. **`ClientOptions::security_qos_flags(flags)` 是整体替换**（tokio 源码注释原话：
//      "calling this function would override that value completely with the argument specified"），
//      所以将来任何一处调用它都可能把 IDENTIFICATION 换掉，而**不会有任何东西报错**；
//   2. tokio 未来版本可以改这个默认值——那时我们这边一行都不变，防护却没了。
//
// ⇒ 所以本仓库**不依赖那个默认**：`windows_transport::connect` 显式设置
// [`CLIENT_QOS_IDENTIFICATION_ONLY`]（值与原默认相同），并由下面的编译期断言 + 单测 +
// 源级守卫三层钉住。这三层的分工：
//   - **编译期断言**：常量一旦被改成"允许模拟"，编译直接失败（最强的一层）；
//   - **单测**：判据本身（哪些位组合算"只识别"）在任意平台上被穷举；
//   - **源级守卫**：将来有人在别处再设一次 SQOS，必须用同一个常量（写法层，盲点见那条测试）。

/// `SECURITY_IDENTIFICATION`：**只识别**（服务端能确认"这是你的进程"，但拿不到可用凭据）。
/// 编码：模拟级别在 bit 16–17，1 = identification。
pub(crate) const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
/// `SECURITY_SQOS_PRESENT`：**不设它，上面那几位会被内核忽略**、退回"允许模拟"的默认值。
/// ⇒ 它和级别位必须**同时**在场，只写前者或只写后者都不成立。
pub(crate) const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;

/// 模拟级别占的位（0 = anonymous，1 = identification，2 = impersonation，3 = delegation）。
const IMPERSONATION_LEVEL_MASK: u32 = 0x0003_0000;

/// **我们连管道时显式设置的**那组 SQOS 标志（值等于 tokio 的默认，但由我们声明）。
pub(crate) const CLIENT_QOS_IDENTIFICATION_ONLY: u32 = SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT;

/// 判据：这组 SQOS 标志是不是"服务端只能识别、不能模拟"。
///
/// 两个条件缺一不可，而且**两个方向都有人会写错**：
/// - 少了 [`SECURITY_SQOS_PRESENT`] ⇒ 级别位被忽略 ⇒ 内核用默认（允许模拟）；
/// - 级别位不是 identification（anonymous / impersonation / delegation）⇒ 要么更松，
///   要么把服务端挡得连"这是谁"都认不出（anonymous 会让正常的对端校验失去意义）。
pub(crate) const fn client_qos_prevents_server_impersonation(flags: u32) -> bool {
    flags & SECURITY_SQOS_PRESENT != 0
        && flags & IMPERSONATION_LEVEL_MASK == SECURITY_IDENTIFICATION
}

/// **编译期断言**：我们真正传给 tokio 的那组标志必须满足上面那条判据。
///
/// 这是本仓库纪律里最强的一层（`docs/testing/09` §㊽ 的层级里的第 3 档：**结构上无法表达那个
/// 错误**）——有人把常量改成"允许模拟"，**编译当场失败**，而不是等到某次真机上被冒充之后
/// 才发现。它比运行时断言强，因为运行时断言要跑得到那条路径才算数，而这条路径在 macOS/Linux
/// 上根本编不出来。
const _: () = assert!(
    client_qos_prevents_server_impersonation(CLIENT_QOS_IDENTIFICATION_ONLY),
    "客户端 SQOS 常量必须是「只识别、不模拟」（SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT）——\
     它决定服务端能不能模拟我们这个进程，见本文件 SQOS 那一节的注释"
);

// ── Win32 错误码（硬编码理由见文件头）────────────────────────────────────────────
/// `ERROR_FILE_NOT_FOUND`：管道名上一个实例都没有 ⇒ 对 std 来说是 `ErrorKind::NotFound`
/// ⇒ 上层读成"daemon 没在跑"。**它不是本模块的判据**（判定在上层，按 `ErrorKind`），只是在
/// 这里给"三类失败"这件事一个可引用的名字，见 `tests::the_three_classes_do_not_share_raw_error_codes`。
///
/// ⚠️ `allow(dead_code)` 的理由：它**唯一的消费者是测试**（判据用例 + Windows 上那条与
/// `windows_sys` 逐项比对的用例），所以非测试构建里它确实没人用。留着而不是删掉，是因为
/// §2.4 那张"三类互不混淆"的表需要一个可移植的落点，而删掉它就只能把这条判据留回
/// `cfg(windows)`（本仓库 CI 看不到）。**别顺手把它挪到别处或删掉**——上面那条比对用例会在
/// Windows 上变红（抄错数字的后果本来是不响的）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ERROR_FILE_NOT_FOUND: u32 = 2;
/// `ERROR_ACCESS_DENIED`。`first_pipe_instance(true)` 撞上已存在的名字时返回的就是它（T1）。
pub(crate) const ERROR_ACCESS_DENIED: u32 = 5;
pub(crate) const ERROR_BROKEN_PIPE: u32 = 109;
/// `ERROR_PIPE_BUSY`：**客户端** `connect` 时的重试信号（对面正在换 instance）。
/// 它**不属于**服务端 accept 的可恢复集合，见 [`is_transient_connect_failure`]。
pub(crate) const ERROR_PIPE_BUSY: u32 = 231;
pub(crate) const ERROR_NO_DATA: u32 = 232;
pub(crate) const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
pub(crate) const ERROR_OPERATION_ABORTED: u32 = 995;

// ── 时序常数 ────────────────────────────────────────────────────────────────────
/// 客户端 `connect` 遇到 `ERROR_PIPE_BUSY` 时的重试总预算。取值理由：稳态窗口的正常长度是
/// **微秒级**（`Listener::accept` 里"等到连接 → 建下一个 instance"两步之间），预算只需要覆盖
/// "对面正好在换 instance"这一瞬间；给 2 秒是因为它同时也要覆盖"daemon 刚启动、第一版
/// instance 还没建好就被连了"这种冷启动场景，而 2 秒远小于任何用户能感知的等待。
pub(crate) const BUSY_RETRY_BUDGET: Duration = Duration::from_secs(2);
pub(crate) const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// 可恢复的连接失败之后、重新进入等待之前的**限速**（不是重试预算——`Listener::accept` 那个
/// 循环永远不放弃服务，所以不需要预算）。
///
/// 需要它的理由只有一个：万一某条 instance 的 `connect` **立即**失败（而不是等到某个客户端
/// 来才失败），不留间隔的话这个循环会变成"建一条、毁一条"的热循环，CPU 打满而 daemon 谁也
/// 服务不了——那正是本仓库最不想要的那种"看起来还活着"的失效。20ms 的理由：此时管道上
/// **有** instance 可连（新的那条已经先建好了），客户端拿到的是 `ERROR_PIPE_BUSY`，而客户端
/// 自带 [`BUSY_RETRY_BUDGET`] 的重试预算，20ms 完全落在里面、代价不可观测；同时它把最坏情况
/// 压到"每秒最多 50 次建/毁内核对象"这个量级。
pub(crate) const TRANSIENT_FAILURE_BACKOFF: Duration = Duration::from_millis(20);

/// 服务端**补建**一条 instance 失败后的重试预算与间隔（`Listener::refill`）。
///
/// 🔴 **这个预算必须短，而且不能是"重试到成功为止"**——它跟 [`BUSY_RETRY_BUDGET`] 是**两类**
/// 窗口，方向相反：
///
/// ```text
/// 稳态换 instance（有客户端连着的 instance 还在）  →  客户端拿到 ERROR_PIPE_BUSY      →  可以长，客户端会重试
/// 补建失败（最后一个 instance 关闭之后名字不解析）  →  客户端拿到 ERROR_FILE_NOT_FOUND →  必须短
/// ```
///
/// 后者的 `ERROR_FILE_NOT_FOUND` 正是上层读成"daemon 没在跑"的那个信号
/// （`cli/update.rs::socket_is_gone_error` 会据此去替换二进制）。
///
/// ⚠️ **要把这个窗口的开头说准**：它**不是**从"补建失败"那一刻开始，而是从**最后一个 pipe
/// instance 关闭**那一刻开始——补建失败时刚交出去的那条 instance 还连着一个客户端，管道名照样
/// 解析得到，此时来的客户端拿到的是**可重试的** `ERROR_PIPE_BUSY`。所以：
///
/// - 对 CLI 探测这类"连上就关"的短连接：窗口 ≈ 整个补建重试预算（最坏情况，按它定）；
/// - 对一条正在长聊的连接：窗口可以是 0（某次 refill 在客户端断开之前就成功了）。
///
/// ⇒ **按最坏情况（短连接）定预算，不能拿"反正有客户端连着"来放宽它。** 这里只争取一小段
/// "资源紧张过去了"的时间窗；再等下去，收益为零而代价是把"看着还活着、谁也连不上"这个状态
/// 拖长。超预算之后如实带上**原始错误码**退出，把恢复责任交还给上层的自动拉起。
///
/// 200ms 的取值理由：它覆盖得了"瞬时资源紧张"（`ERROR_NOT_ENOUGH_MEMORY` /
/// `ERROR_TOO_MANY_OPEN_FILES` 这类内核对象耗尽），又远短于任何人类感知阈值；
/// 8 次尝试（200/25）足以让"偶发一次失败"不变成 daemon 退出。
/// 关系断言见 `tests::the_two_windows_have_opposite_budget_requirements`。
pub(crate) const REFILL_RETRY_BUDGET: Duration = Duration::from_millis(200);
pub(crate) const REFILL_RETRY_INTERVAL: Duration = Duration::from_millis(25);

// ── 判据 ────────────────────────────────────────────────────────────────────────
/// `connect()` 失败的两种含义，本函数判的是"**这次连接没成**"（可恢复），而不是"错误严重
/// 不严重"。
///
/// 判据是**服务别人的能力有没有受损**：客户端在握手期间走掉，废掉的只是这一条 instance，
/// daemon 补一条新的就能继续服务——它跟"下一条连接会不会也失败"无关。四种已知的都属于
/// 这一类（全部是"对面不在了"这一族，不是"本机出了事"）：
///
/// - [`ERROR_NO_DATA`]：客户端把句柄关在 `ConnectNamedPipe` 完成之前（最常见的一种——CLI
///   探测"daemon 在不在"就是开一下管道再关掉）；
/// - [`ERROR_PIPE_NOT_CONNECTED`]：对面已经不在管道上了；
/// - [`ERROR_BROKEN_PIPE`]：管道已被对端结束；
/// - [`ERROR_OPERATION_ABORTED`]：这次等待被中止（句柄关闭 / 取消）。
///
/// 🔴 **其余一律按不可恢复处理（返回 `false`），这是有意的取舍**：认不出的 Win32 错误不往
/// "继续服务"那边归，宁可让 daemon 带着**原始错误码**退出（`run_with_paths` 会把 `Err`
/// 打出来，`cli::daemon` 以 `Infra` 收场），也不把一个可能是"权限坏了 / 内部状态坏了"的
/// 错误静默降级成"再试一条 instance"。
///
/// 代价是**已知且可修**的：真出现一个良性但没列进这四种的错误码，daemon 会退出，表现为
/// CLI 反复报告 daemon 起不来；那时从日志里的原始错误码把它补进这张表即可（`accept` 里
/// 那条 warn 会带上 `code=`，就是为了让这一步能靠现场日志完成）。反过来的代价
/// （认不出的一律容忍）是一条永远刷屏的 warn + 一个"看着活着、谁也连不上"的 daemon——
/// 那正是本仓库最不想要的那种失效。
pub(crate) fn is_transient_connect_failure(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error().map(|code| code as u32),
        Some(ERROR_NO_DATA)
            | Some(ERROR_PIPE_NOT_CONNECTED)
            | Some(ERROR_BROKEN_PIPE)
            | Some(ERROR_OPERATION_ABORTED)
    )
}

/// `CreateNamedPipeW` 的这次失败是不是"**名字已被占用**"（威胁模型 T1 的判据面）。
///
/// 单独一个函数而不是散在 `bind` 里写 `raw == Some(5)`：一来 5 这个数字不该出现在业务分支
/// 里，二来这个判断是 T1 全部文案的触发条件，值得有一条能跑的单测钉着（`windows_transport`
/// 整块是 `cfg(windows)`，写在那边等于本仓库的 CI 永远看不到它）。
pub(crate) fn bind_failure_is_name_in_use(raw_os_error: Option<i32>) -> bool {
    raw_os_error == Some(ERROR_ACCESS_DENIED as i32)
}

/// T1（抢注管道名）的诊断文案。
///
/// 🔴 **要点明两种成因 + 说出错误码的名字**：`ERROR_ACCESS_DENIED` 单独看会把人送去查 ACL，
/// 而这里的真实原因通常是**名字已被占用**（另一个 daemon 正在跑，或者同机另一个用户抢先建了
/// 这个名字）。`raw=` 保留原始码，便于现场把新看到的码补进判据表。
pub(crate) fn name_in_use_message(name: &str, raw: u32) -> String {
    format!(
        "命名管道 {name} 上已经有实例，本进程不接管它（raw={raw}，ERROR_ACCESS_DENIED）。\n  \
         两种成因：① 已经有一个 daemon 在这个身份上运行；\
         ② 同机另一个用户抢先创建了这个管道名（管道名在全局命名空间里，任何本机用户都建得出）。\n  \
         先确认 `forge daemon status`；若确认没有自己的 daemon 在跑，说明这个名字被别人占着，\
         换一个 identity（`--sock`）或等下一个人释放。\n  \
         注意：这个错误码不是 ACL / 权限问题——本进程自己的管道安全描述符是显式构造的\
         （只允许当前用户）。它来自「名字已被占用」这一条，别去改 DACL。"
    )
}

/// 对端不是当前用户时返回的错误（威胁模型 T2）。
///
/// 🔴 **错误 kind 的选择是这一条防护的一部分，不是随便挑的**：必须是**非 `NotFound`**。
/// `cli/update.rs::socket_is_gone_error` 把 `ErrorKind::NotFound` 读成"daemon 没在跑"，
/// 而那个判断的下一步动作是**替换二进制**——被假 daemon 骗成"没在跑"，正是本防护要拦的
/// 后果（真 daemon 可能正在跑，覆盖它就是批次 4 明令禁止的"覆盖正在运行的 forge.exe"）。
/// `PermissionDenied` 落在 `socket_is_gone_error` 的 `_ => false` 那一支 ⇒ 上层中止而不是
/// 去换文件，方向正确。
pub(crate) fn peer_identity_rejected(name: &str, detail: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "命名管道 {name} 的另一端不是当前用户，拒绝使用这条连接: {detail}\n  \
             管道名在全局命名空间里、任何本机用户都建得出同名管道，所以连上了也必须是**我们**的 \
             daemon 才可以用它。\n  \
             这一条不是「连不上 daemon」：对方的进程存在、只是不属于你。\
             不要据此去替换 forge 二进制（真正的 daemon 可能还在跑）。"
        ),
    )
}

/// T3 的安全描述符 SDDL：一条**受保护的** DACL，只给指定用户完全访问。
///
/// 🔴 **不依赖默认安全描述符**（docs/design/34 §3.1 第 2 条）：命名管道的默认描述符允许
/// 本机所有用户连接（`\\.\pipe\` 的通用默认就是"Everyone 可读写"），那等于把 daemon 的 IPC
/// 暴露给同机器的任何进程。所以显式构造：`D:` 是 DACL，`P` 表示"受保护"（不继承、不被上层
/// 放宽），ACE 是"只给这一个 SID 完全访问"。
///
/// ⚠️ **有意不为 LocalSystem / Administrators 加 ACE**，与设计文档"只允许当前用户访问"逐字
/// 一致：管理员本来就可以通过取得所有权绕过任何 DACL，为他们多写一条 ACE 不会增加可用性，
/// 只会让这条规则看起来比实际松（T5 明确不防）。
pub(crate) fn owner_only_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;{user_sid})")
}

/// 对端进程的用户 SID 是不是我们自己（T2 的判据面）。
///
/// **失败关闭**：SID 为空串、或长得不像一个 SID ⇒ 一律 `false`（拒绝）。理由：这条判断的
/// 全部价值在于"不等就拒绝"，而"两边都读空了"恰恰会让 `==` 变成 `true`——一条只在这一格
/// 失效的护栏（`docs/testing/09` §117 那一族：二元判定的"否则"分支会把不属于任何一类的值
/// 悄悄收进某一类，而收进哪一类纯属巧合）。
///
/// 比较**忽略 ASCII 大小写**：两侧都来自 `ConvertSidToStringSidW`（规范大写形式），忽略
/// 大小写只是不让"将来某个来源给了小写"变成一次**误拒**（把自家 daemon 挡在门外），而误拒
/// 的方向不会放宽任何东西——要透过这条判断仍然必须持有同一个 SID。
pub(crate) fn server_is_current_user(server_sid: &str, our_sid: &str) -> bool {
    if !looks_like_a_sid(server_sid) || !looks_like_a_sid(our_sid) {
        return false;
    }
    server_sid.eq_ignore_ascii_case(our_sid)
}

/// SID 的字符串形式恒以 `S-1-` 开头（revision 恒为 1），且不含空白。
/// 判"拿到的到底是不是一个 SID"，不是判"这个 SID 存不存在"。
///
/// ⚠️ 前缀比较**同样忽略 ASCII 大小写**：否则它会先于 [`server_is_current_user`] 把
/// `s-1-5-21-…` 判成"不是一个 SID"，于是"比较忽略大小写"这个决定在进入比较之前就被吃掉了。
/// （写这一版时正是这样：`only_the_same_user_passes_the_peer_check` 那条测试当场把它抓出来。）
fn looks_like_a_sid(sid: &str) -> bool {
    sid.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("S-1-"))
        && !sid.chars().any(char::is_whitespace)
}

/// 由 identity + 用户 SID 派生出管道全名。
///
/// - **含 SID**：管道名在全局命名空间里，两个用户的 forge 撞名的后果是"第二个人起不来"。
///   用 SID（而不是 `USERNAME` 环境变量）是因为环境变量可以随便改，而 SID 是内核给的。
/// - **含 identity**：`--sock` 覆盖要能真的换一个实例（父子进程约定非默认路径、测试并行）。
/// - **字节串而不是路径**：identity 只当字节用，不做任何路径语义（它在 Windows 上不是文件）。
/// - 🔴 **用 `to_string_lossy()` 而不是 `as_encoded_bytes()`**：后者的编码是"未指定、且可能
///   随 Rust 版本变化"的，而管道名是**父子进程之间——甚至是升级前后两个不同版本的 forge
///   之间——的约定**：老 daemon 还在跑、新 CLI 起来时，两边算出的名字必须一样。名字一旦随
///   工具链漂移，CLI 找不到正在运行的 daemon 就去拉起一个新的，而 flock 又会拒绝它，用户看到
///   的是"daemon 起不来"。代价是**两条经 lossy 转换后相同的**非 UTF-8 identity 会撞名——
///   在"identity 是 `~/.forge/daemon.sock` 或用户显式给的 `--sock`"这个用途下不构成问题。
pub(crate) fn pipe_name_for(user_sid: &str, identity: &OsStr) -> String {
    let mut hasher = Sha256::new();
    hasher.update(user_sid.as_bytes());
    hasher.update([0u8]);
    hasher.update(identity.to_string_lossy().as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(r"\\.\pipe\forge-{}", &hex[..32])
}

/// 有界重试：`attempt` 失败后按 `interval` 重试，`budget` 用完就如实返回**最后一次的原始
/// 错误**。
///
/// 三个设计点，每个都有理由：
///
/// 1. **预算有界**：失败之后必须能响（把原始错误交给调用方去退出 / 上报），不能变成静默空转。
/// 2. **返回原始 `io::Error`**，不包一层"重试了 N 次"的新错误——原始错误码是现场补判据表的
///    唯一依据（见 [`is_transient_connect_failure`] 的注释）。
/// 3. **先尝试、再判预算**：预算为 0 时仍然尝试**一次**（否则"零预算"会静默变成"什么都不
///    做"，而调用方以为自己试过了）。
///
/// ⚠️ **是 `async` 的**：调用点在 tokio 任务里，`std::thread::sleep` 会占住一个 runtime 工作
/// 线程（这个 daemon 的 accept 循环与所有连接处理共享同一批线程）。
pub(crate) async fn bounded_retry<T>(
    budget: Duration,
    interval: Duration,
    mut attempt: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err);
                }
                tokio::time::sleep(interval).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // ── 判据表 ──────────────────────────────────────────────────────────────────

    /// 【P1 的判别力所在】"这次连接没成"必须被认成可恢复——否则 `accept` 会把 `Err` 冒泡给
    /// `run_with_paths`，daemon 因为某个客户端连上就断而整个退出。
    ///
    /// 变异验证：把 [`is_transient_connect_failure`] 里的 `ERROR_NO_DATA` 删掉，这条变红
    /// （它是四种里现场最可能真的出现的那个：CLI 探测"daemon 在不在"就是开一下管道再关掉）。
    #[test]
    fn client_side_disconnects_are_recoverable() {
        for code in [
            ERROR_NO_DATA,
            ERROR_PIPE_NOT_CONNECTED,
            ERROR_BROKEN_PIPE,
            ERROR_OPERATION_ABORTED,
        ] {
            let err = std::io::Error::from_raw_os_error(code as i32);
            assert!(
                is_transient_connect_failure(&err),
                "错误码 {code} 是「对面不在了」这一类，必须按可恢复处理\
                 （否则一个连上就断的客户端会让 daemon 退出）"
            );
        }
    }

    /// 反方向：认不出的（含权限、句柄、无 OS 错误码的）**不许**被归进"可恢复"。这条是
    /// `accept` 那句"认不出的错误按原样升级"的判据面——它红就意味着某个真实故障会被静默
    /// 降级成"再试一条 instance"，daemon 看着活着但谁也连不上。
    #[test]
    fn unrecognized_failures_stay_fatal() {
        // `ERROR_ACCESS_DENIED`：真实权限问题，本仓库明确要求不静默吞掉。
        // 6 = `ERROR_INVALID_HANDLE`；`0` = `ERROR_SUCCESS`，绝不该出现在失败路径上。
        for code in [ERROR_ACCESS_DENIED, 6, 0] {
            let err = std::io::Error::from_raw_os_error(code as i32);
            assert!(
                !is_transient_connect_failure(&err),
                "错误码 {code} 不在判据表里，必须按不可恢复处理（不许静默降级）"
            );
        }
        // 没有 OS 错误码的错误（本地构造的、或者不是从 Win32 冒上来的）同样不归进可恢复。
        let err = std::io::Error::other("不是 Win32 错误");
        assert_eq!(err.raw_os_error(), None);
        assert!(
            !is_transient_connect_failure(&err),
            "拿不到原始错误码 ⇒ 判不出它是不是「对面不在了」，一律按不可恢复处理"
        );
    }

    /// `ERROR_PIPE_BUSY` 是**客户端 connect 时**的重试信号，不是服务端 accept 的可恢复失败：
    /// 把它塞进那张表会让 accept 把「对面正在换 instance」当成「客户端走掉了」——两件事的
    /// 正确动作不同（重试 vs 丢实例重建），混淆之后那个 warn 日志也会说谎。
    #[test]
    fn pipe_busy_is_a_client_side_signal_only() {
        let busy = std::io::Error::from_raw_os_error(ERROR_PIPE_BUSY as i32);
        assert!(
            !is_transient_connect_failure(&busy),
            "ERROR_PIPE_BUSY 不属于服务端 accept 的可恢复集合"
        );
    }

    /// §2.4 的三类失败必须在**原始码**这一层就是分开的：上层对它们的下一步动作不同
    /// （自动拉起 / 重试 / 中止）。
    ///
    /// ⚠️ **这条之所以能放在可移植单测里，而"std 把它映射成什么 `ErrorKind`"那条不能**：
    /// 这里只比原始码（本模块自己的判断），不依赖 `std` 对 Win32 码的映射表——而
    /// `ErrorKind` 的映射是**平台相关**的（在 macOS/Linux 上 `from_raw_os_error(2)` 是
    /// `ENOENT`，恰好也映射成 `NotFound`，于是同一条断言在这里会**因为另一个原因**变绿，
    /// 那是一条假绿）。`ErrorKind` 那一条留在 `windows_transport.rs` 的 `cfg(windows)` 测试里。
    #[test]
    fn the_three_classes_do_not_share_raw_error_codes() {
        let not_running = ERROR_FILE_NOT_FOUND;
        let busy = ERROR_PIPE_BUSY;
        // 「不是我们的人」是**自造**错误，没有原始码——这正是它能跟上面两类分开的原因。
        let rejected = peer_identity_rejected(r"\\.\pipe\forge-x", "对端是 S-1-5-21-9");
        assert_eq!(
            rejected.raw_os_error(),
            None,
            "对端身份校验失败不许携带 Win32 原始码：带上之后它就可能和上面两类的码撞上，\
             而上层正是按「有没有 / 是哪个原始码」来决定下一步动作的"
        );
        assert_ne!(not_running, busy, "「没在跑」与「在换 instance」必须是两个码");
        assert!(!is_transient_connect_failure(&std::io::Error::from_raw_os_error(
            not_running as i32
        )));
    }

    /// T1 的判据：占名以 `ERROR_ACCESS_DENIED` 的形式暴露（MSDN：`first_pipe_instance(true)`
    /// 撞上已存在的名字时返回它）。判错了的后果是文案永远不会出现——而"没有文案"和"没占名"
    /// 在日志上完全同形。
    #[test]
    fn name_in_use_is_recognized_by_its_raw_code() {
        assert!(bind_failure_is_name_in_use(Some(ERROR_ACCESS_DENIED as i32)));
        for raw in [Some(ERROR_PIPE_BUSY as i32), Some(0), None] {
            assert!(
                !bind_failure_is_name_in_use(raw),
                "raw={raw:?} 不是「名字被占」，不许按占名去报（会把真实故障说成占名）"
            );
        }
    }

    /// T1 的文案必须**可据以行动**：说清是哪条管道、点明两种成因、带上原始码、并且明确
    /// 阻止"这是权限问题 ⇒ 去改 ACL"这个错误方向。
    #[test]
    fn the_name_in_use_message_is_actionable() {
        let msg = name_in_use_message(r"\\.\pipe\forge-abc", ERROR_ACCESS_DENIED);
        for needle in [
            r"\\.\pipe\forge-abc",
            "已经有实例",
            "另一个用户",
            "raw=5",
            "ERROR_ACCESS_DENIED",
            "ACL",
        ] {
            assert!(msg.contains(needle), "文案里必须有 {needle:?}: {msg}");
        }
        assert!(
            msg.contains("不是 ACL"),
            "必须明确否掉「这是权限问题 ⇒ 去查 ACL」这条错误方向（那正是这个码会把人送去的地方）: {msg}"
        );
    }

    /// T2 的一半（能在无第二账户的机器上测的那一半）：对端校验失败时给出的错误**必须是
    /// 非 `NotFound`**，否则会被上层读成"daemon 没在跑"、进而去换二进制。
    #[test]
    fn peer_rejection_is_not_reported_as_a_missing_daemon() {
        use std::io::ErrorKind;
        let err = peer_identity_rejected(
            r"\\.\pipe\forge-x",
            "对端是 S-1-5-21-9，当前用户是 S-1-5-21-1",
        );
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_ne!(
            err.kind(),
            ErrorKind::NotFound,
            "被假 daemon 骗成「没在跑」正是这条防护要拦的后果：\
             `forge update` 会据此去覆盖一个可能正在运行的二进制"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(r"\\.\pipe\forge-x") && msg.contains("不是当前用户"),
            "错误要点明是哪条管道、以及判据: {msg}"
        );
    }

    /// T2 的核心判据面：**同一用户放行、不同用户拒绝、读不出来一律拒绝**。
    ///
    /// 这条是本模块存在的最大理由之一——它原本写在 `cfg(windows)` 里，本仓库的 Linux/macOS
    /// CI 一次都执行不到。
    #[test]
    fn only_the_same_user_passes_the_peer_check() {
        let ours = "S-1-5-21-1111111111-2222222222-3333333333-1001";

        assert!(
            server_is_current_user(ours, ours),
            "同一用户的 SID 必须放行（否则连自家 daemon 都连不上，那是比不防更糟的形态）"
        );
        assert!(
            !server_is_current_user("S-1-5-21-1111111111-2222222222-3333333333-1002", ours),
            "同一台机器上另一个用户的 SID 必须拒绝"
        );
        assert!(
            !server_is_current_user("S-1-5-18", ours),
            "LocalSystem（S-1-5-18）不是当前用户，必须拒绝"
        );
        // 大小写：两侧都来自 ConvertSidToStringSidW（规范大写），这里只是不让将来某个来源
        // 给小写时变成一次**误拒**；放宽的方向不引入任何新主体。
        assert!(
            server_is_current_user("s-1-5-21-1111111111-2222222222-3333333333-1001", ours),
            "大小写差异不应该把自家 daemon 挡在门外"
        );
    }

    /// **失败关闭**：读不出 SID 时不许"两边都空所以相等"——那正是 §117 那一族（二元判定的
    /// 否则分支把不属于任何一类的值收进某一类，而收进哪一类纯属巧合）。
    #[test]
    fn an_unreadable_sid_never_matches() {
        assert!(
            !server_is_current_user("", ""),
            "两侧都没有 SID 时必须拒绝，不能因为「都空」就判成相等——这条判断的全部价值在于「不等就拒绝」"
        );
        for bad in ["", "  ", "admin", "S-1-", "1-5-18", "S-1-5-18 extra"] {
            assert!(
                !server_is_current_user(bad, "S-1-5-18"),
                "{bad:?} 不是一个 SID ⇒ 必须拒绝（失败关闭）"
            );
            assert!(
                !server_is_current_user("S-1-5-18", bad),
                "自己这侧的 SID 读成 {bad:?} 时同样必须拒绝"
            );
        }
    }

    /// T3：安全描述符必须是**受保护**的、**恰好一条** ACE、且只给**传入的那个 SID**。
    ///
    /// 用逐字比对而不是"包含某些子串"：`D:P(A;;GA;;;SID)` 这个形状是设计文档写死的一条
    /// （§3.1 第 2 条），任何放宽（掉 `P`、加一条 `WD`、把 GA 换掉）都该逼着改的人先想一遍。
    #[test]
    fn the_acl_grants_exactly_the_current_user() {
        let sid = "S-1-5-21-1111111111-2222222222-3333333333-1001";
        assert_eq!(owner_only_sddl(sid), format!("D:P(A;;GA;;;{sid})"));

        let sddl = owner_only_sddl(sid);
        assert!(
            sddl.starts_with("D:P("),
            "必须是**受保护**的 DACL（`P` 掉不得：掉了就会继承上层、可能被放宽）: {sddl}"
        );
        assert_eq!(sddl.matches('(').count(), 1, "只许有一条 ACE: {sddl}");
        // 这些是 Windows 的「众所周知名」（well-known）主体别名，出现任何一个都意味着
        // 这条 DACL 比"只允许当前用户"松。SID 串本身只有数字与短横，不会误伤。
        for alias in ["WD", "AN", "AU", "BU", "SY", "BA", "IU", "SU", "CO", "AC"] {
            assert!(
                !sddl.contains(alias),
                "SDDL 里不许出现众所周知名 {alias}（Everyone/Anonymous/Users/...）: {sddl}"
            );
        }
    }

    // ── 管道名 ──────────────────────────────────────────────────────────────────

    /// 管道名必须**同时**取决于用户与 identity：任一退化都会让两个实例撞在一起。
    ///
    /// ⚠️ 这条比它取代的那条（原来在 `cfg(windows)` 里、用**真实当前用户 SID**）多覆盖一半：
    /// 那边测不出"SID 参与了推导"，因为在同一台机器上跑，SID 恒定——把 SID 从哈希输入里
    /// 删掉，它照样绿。这里可以喂两个不同的 SID。
    #[test]
    fn the_pipe_name_depends_on_both_the_user_and_the_identity() {
        let sid_a = "S-1-5-21-1111111111-2222222222-3333333333-1001";
        let sid_b = "S-1-5-21-1111111111-2222222222-3333333333-1002";
        let id_a = PathBuf::from(r"C:\Users\me\.forge\daemon.sock");
        let id_b = PathBuf::from(r"C:\Users\me\.forge\other.sock");

        let name = pipe_name_for(sid_a, id_a.as_os_str());
        assert_ne!(
            name,
            pipe_name_for(sid_a, id_b.as_os_str()),
            "identity 必须参与推导（否则 `--sock` 覆盖与测试并行都退化成「永远连到同一个」）"
        );
        assert_ne!(
            name,
            pipe_name_for(sid_b, id_a.as_os_str()),
            "用户 SID 必须参与推导（否则同机两个用户的 forge 会撞名，第二个人起不来）"
        );
        assert_eq!(
            name,
            pipe_name_for(sid_a, id_a.as_os_str()),
            "同一个 (SID, identity) 两次推导必须一致——父子进程靠这个约定碰头"
        );
    }

    /// 名字必须是**全局命名空间里的**全名（`\\.\pipe\` 前缀不能省），且形状固定
    /// （`forge-` + 32 位十六进制）——`display()` 把它当成"地址"印给人看。
    #[test]
    fn the_pipe_name_has_a_fixed_global_namespace_shape() {
        let name = pipe_name_for("S-1-5-18", PathBuf::from("/tmp/x").as_os_str());
        assert!(
            name.starts_with(r"\\.\pipe\forge-"),
            "必须是本机命名空间里的全名（少了前缀就不是同一条管道）: {name}"
        );
        let hex = name.trim_start_matches(r"\\.\pipe\forge-");
        assert_eq!(hex.len(), 32, "固定长度，见 pipe_name_for: {name}");
        assert!(
            hex.chars().all(|c| c.is_ascii_hexdigit()),
            "是十六进制摘要，不该出现别的字符: {name}"
        );
    }

    /// identity 里出现非 UTF-8 字节时**不许 panic**（`to_string_lossy` 的兑现），且结果稳定。
    /// 这一支只在 unix 上构造得出来；Windows 上的等价情形（含代理对/非 BMP 字符的路径）
    /// 是真机项，见 docs/design/34 §5.2 第 13 项（路径含空格和中文）。
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_identity_does_not_panic() {
        use std::os::unix::ffi::OsStrExt;
        let raw = OsStr::from_bytes(b"/tmp/\xff\xfe.sock");
        let name = pipe_name_for("S-1-5-18", raw);
        assert!(name.starts_with(r"\\.\pipe\forge-"), "{name}");
        assert_eq!(name, pipe_name_for("S-1-5-18", raw), "同一条 identity 必须稳定");
    }

    // ── 客户端 SQOS（T2 前半）────────────────────────────────────────────────────

    /// 判据必须**只在**"级别位就是 identification、且 SQOS_PRESENT 在场"时为真。
    ///
    /// 覆盖的不是"我们的常量对不对"（那由编译期断言管），而是**判据本身**：将来有人放宽它
    /// （比如把"必须 PRESENT"删掉、或把级别比较改成 `!= anonymous`），负例这一半会立刻变红。
    #[test]
    fn only_identification_with_sqos_present_counts_as_impersonation_proof() {
        // 只在本模块里出现、且只被测试用到的负例取值（生产代码不引用它们，免得变成
        // "恒不被使用"的死常量）。
        const SECURITY_ANONYMOUS: u32 = 0x0000_0000;
        const SECURITY_IMPERSONATION: u32 = 0x0002_0000;
        const SECURITY_DELEGATION: u32 = 0x0003_0000;

        assert!(
            client_qos_prevents_server_impersonation(CLIENT_QOS_IDENTIFICATION_ONLY),
            "我们自己声明的那组标志必须通过判据（否则编译期断言早就拦住了，这里只是为了可读）"
        );
        // 单独一位：必须两个条件同时成立，缺一不可。
        assert!(
            !client_qos_prevents_server_impersonation(SECURITY_IDENTIFICATION),
            "少了 SECURITY_SQOS_PRESENT ⇒ 级别位被内核忽略、退回「允许模拟」的默认值"
        );
        assert!(
            !client_qos_prevents_server_impersonation(SECURITY_SQOS_PRESENT),
            "只写了 PRESENT 没写级别 ⇒ 级别 0（anonymous），同样不是 identification"
        );

        // 更松的级别：这两种是真正的"降级"，必须为假。
        for level in [
            SECURITY_ANONYMOUS,
            SECURITY_IMPERSONATION,
            SECURITY_DELEGATION,
        ] {
            let flags = SECURITY_SQOS_PRESENT | level;
            assert!(
                !client_qos_prevents_server_impersonation(flags),
                "级别 {level:#x} 不是 identification ⇒ 不许判成「防住了模拟」"
            );
        }

        // 0 与完全没有 SQOS 的普通文件标志：同样必须为假（内核会退回默认的允许模拟）。
        assert!(!client_qos_prevents_server_impersonation(0));

        // 级别位之外的位（tokio 还会 OR 上 FILE_FLAG_OVERLAPPED）不该影响判断。
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        assert!(
            client_qos_prevents_server_impersonation(
                CLIENT_QOS_IDENTIFICATION_ONLY | FILE_FLAG_OVERLAPPED
            ),
            "别人的位（OVERLAPPED 之类）不该把这条判据弄红"
        );
    }

    /// 🔴 **源级守卫**：客户端 SQOS 的每一处设置都必须用那个被编译期断言钉死的常量。
    ///
    /// 它防的是**未来**：`ClientOptions::security_qos_flags()` 是**整体替换**，所以在别处再设
    /// 一次（或者把 `connect` 里那处改成字面量）都可能把 IDENTIFICATION 换掉，而**不会有任何
    /// 东西报错**——tokio 照常接受，管道照常能连，只是防护没了。运行期查不到这件事
    /// （`ClientOptions` **没有 getter**，读不到自己设了什么），所以只能查源码。
    ///
    /// ⚠️ **它约束的是"写法"不是"语义"，盲点写在下面**（`docs/testing/09` §110：这类守卫是
    /// 最后手段，用它时必须把盲区写在断言旁边）：
    ///
    /// - 只扫 `src/daemon/` 这棵树——这一层是它唯一可能的落点，但**扫不到别的目录**；
    /// - 逐行扫，**以 `//` 开头的整行被跳过**（注释里可以自由提这个名字）⇒ **行尾注释**、
    ///   `/* */` 块注释、字符串字面量里的同名文本都抓不到；
    /// - 别名/宏包装（`use ... as qos; qos(...)`）抓不到。
    ///
    /// ⇒ 它抓的是"顺手写错"，不是"有意绕过"；有意绕过的那一半由编译期断言 + 代码评审管。
    #[test]
    fn every_client_qos_assignment_uses_the_verified_constant() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/daemon");
        let mut files_scanned = 0usize;
        let mut qos_lines: Vec<(String, usize, String)> = Vec::new();
        collect_qos_lines(&root, &mut files_scanned, &mut qos_lines);

        // ── 抽取自检（正向对照，先做）：先证明我扫得到【已知存在】的东西，再看"没有"的那一半。
        // 不做这一步的话，"扫不到问题"和"我扫错了地方"输出完全相同（§㉟/§91 那一族）。
        assert!(files_scanned > 0, "一个文件都没扫到，说明根目录错了: {}", root.display());
        assert_eq!(
            qos_lines.len(),
            1,
            "期望恰好有**一处**设置客户端 SQOS（`windows_transport::connect` 里那处，用的是已验证常量）。\
             实际扫到 {} 处：{:#?}\n⇒ 多了：有人在别处又设了一次（那会整体替换掉 IDENTIFICATION）；\
             少了：那处设置被删了（防护退回依赖 tokio 默认值，而默认值是别人家的）。两种都要看一眼再改这里。",
            qos_lines.len(),
            qos_lines
        );
        for (file, line_no, text) in &qos_lines {
            let t = text.trim();
            assert!(
                t.contains("CLIENT_QOS_IDENTIFICATION_ONLY"),
                "{file}:{line_no} 设置了客户端 SQOS 但用的不是已验证的常量——\
                 整体替换会静默丢掉「服务端不能模拟我们」这层防护:\n  {t}"
            );
            assert!(
                !t.starts_with("//"),
                "{file}:{line_no} 的 SQOS 设置出现在注释里？扫描逻辑不该把注释算进来:\n  {t}"
            );
        }
    }

    /// 递归收集 `*.rs` 里含 `security_qos_flags` 的**非整行注释**。
    /// 抽成函数只是为了上面那条测试读起来是一条判据、不是一段遍历代码。
    fn collect_qos_lines(
        dir: &std::path::Path,
        files_scanned: &mut usize,
        out: &mut Vec<(String, usize, String)>,
    ) {
        // 🔴 这个 needle **故意拆成两半拼**：不拆的话，下面那行 `line.contains(...)` 本身就会被
        // 这条扫描命中（`docs/testing/09` §㊿ 里 `pgrep -f` 自匹配那一族的同一个形状），于是
        // 守卫**永远**报"扫到两处"，而多出来的那一处根本不存在——它会把人送去一个不存在的
        // 第二调用点。拆开之后这一行的源码里不存在完整的 token，扫描不再看得见自己。
        // ⚠️ **不要把它"化简"回一个字面量**（那正是本仓库 §㊿ 那条纪律要求防的顺手改）。
        let needle = concat!("security_qos", "_flags");
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_qos_lines(&path, files_scanned, out);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            *files_scanned += 1;
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("//") {
                    continue;
                }
                if line.contains(needle) {
                    out.push((
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("<unknown>")
                            .to_string(),
                        idx + 1,
                        line.to_string(),
                    ));
                }
            }
        }
    }

    // ── 时序常数之间的关系 ───────────────────────────────────────────────────────

    /// 两个窗口的预算要求**方向相反**（见 [`REFILL_RETRY_BUDGET`] 的文档）：
    /// BUSY 那个可以宽（客户端会重试），"管道上没有 instance"那个必须窄（客户端拿到的是
    /// `NotFound` = "daemon 没在跑"）。
    ///
    /// 这条把三个数之间**必须成立**的关系钉死；单独改任何一个都可能让窗口与兜底错位，
    /// 而错位的后果是静默的（客户端只是偶发地"连不上"）。
    #[test]
    fn the_two_windows_have_opposite_budget_requirements() {
        assert!(
            BUSY_RETRY_INTERVAL < BUSY_RETRY_BUDGET,
            "重试间隔必须严格小于预算，否则 connect 一次都不重试"
        );
        assert!(
            BUSY_RETRY_BUDGET >= Duration::from_secs(1),
            "预算要覆盖启动期窗口（第一个 instance 建好到 accept 循环开始之间，长度取决于\
             启动要做多少事），毫秒级不够"
        );
        assert!(
            REFILL_RETRY_INTERVAL < REFILL_RETRY_BUDGET,
            "同上：间隔小于预算，否则补建一次都不重试"
        );
        assert!(
            REFILL_RETRY_BUDGET < BUSY_RETRY_BUDGET,
            "补建重试必须落在客户端的 BUSY 预算之内，否则这个 daemon 自己制造的窗口会比\
             客户端愿意等待的时间还长"
        );
        assert!(
            REFILL_RETRY_BUDGET <= Duration::from_millis(250),
            "补建重试期间管道上【一个 instance 都没有】，客户端拿到的是 ERROR_FILE_NOT_FOUND\
             （= 上层读成「daemon 没在跑」）⇒ 这个预算必须短。放宽它之前先想清楚\
             「daemon 可能正在跑却被判成没在跑」的下一步动作（`cli/update.rs` 会去换二进制）"
        );
        assert!(
            TRANSIENT_FAILURE_BACKOFF < BUSY_RETRY_INTERVAL,
            "服务端自己的限速要比客户端的一次重试周期更短（此时管道上【有】instance，\
             客户端拿到的是 BUSY，不该让它多绕几圈）"
        );
    }

    // ── 有界重试 ────────────────────────────────────────────────────────────────

    /// 一次就成功时**不重试、不等待**（否则每次正常补建都要白等一个 interval）。
    #[tokio::test]
    async fn a_successful_attempt_does_not_retry() {
        let mut attempts = 0;
        let value = bounded_retry(Duration::from_secs(30), Duration::from_secs(30), || {
            attempts += 1;
            Ok::<_, std::io::Error>(7)
        })
        .await
        .expect("第一次就成功");
        assert_eq!(value, 7);
        assert_eq!(attempts, 1, "成功之后不许再试");
    }

    /// 失败几次之后成功 ⇒ 继续服务**而不是**把失败原样抛出去。这条就是"不因一次失败就退出
    /// daemon"在判据层面的兑现。
    #[tokio::test]
    async fn a_transient_failure_is_retried_until_it_succeeds() {
        let mut attempts = 0;
        let value = bounded_retry(
            Duration::from_secs(30),
            Duration::from_millis(1),
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(std::io::Error::from_raw_os_error(ERROR_NO_DATA as i32))
                } else {
                    Ok("ok")
                }
            },
        )
        .await
        .expect("第三次成功就该返回 Ok");
        assert_eq!(value, "ok");
        assert_eq!(attempts, 3);
    }

    /// 一直失败 ⇒ 预算用完之后如实返回**最后一次的原始错误**（不是包一层的新错误、也不是
    /// 静默成功）：现场要靠这个原始码把新错误码补进判据表。
    #[tokio::test]
    async fn a_persistent_failure_returns_the_original_error_after_the_budget() {
        let budget = Duration::from_millis(20);
        let mut attempts = 0u32;
        let started = std::time::Instant::now();
        let err = bounded_retry(budget, Duration::from_millis(5), || {
            attempts += 1;
            Err::<(), _>(std::io::Error::from_raw_os_error(ERROR_NO_DATA as i32))
        })
        .await
        .expect_err("一直失败必须返回 Err");
        let elapsed = started.elapsed();
        assert_eq!(
            err.raw_os_error(),
            Some(ERROR_NO_DATA as i32),
            "返回的必须是**原始**错误（现场靠这个码补判据表）"
        );
        assert!(
            attempts >= 2,
            "预算内至少要试一次以上，否则「有界重试」就是一句空话（实际 {attempts} 次）"
        );
        assert!(
            elapsed >= budget,
            "预算用完之前不许提前放弃（实际 {elapsed:?} < {budget:?}）"
        );
    }

    /// 零预算**仍然尝试一次**：否则"零预算"会静默变成"什么都没做"，而调用方会以为自己试过。
    #[tokio::test]
    async fn a_zero_budget_still_attempts_once() {
        let mut attempts = 0;
        let err = bounded_retry(Duration::ZERO, Duration::from_secs(30), || {
            attempts += 1;
            Err::<(), _>(std::io::Error::other("boom"))
        })
        .await
        .expect_err("必然失败");
        assert_eq!(attempts, 1, "零预算 != 零尝试");
        assert_eq!(err.to_string(), "boom", "原始错误不该被包装掉");
    }
}
