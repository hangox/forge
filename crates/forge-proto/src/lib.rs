//! forge-proto —— 协议类型，由 manager/schema/*.ts（zod）经 schema/*.json（JSON Schema）
//! 用 typify 生成。生成逻辑见 build.rs；生成产物不提交进仓库，每次 `cargo build` 从
//! schema/*.json 现场生成，因此 Rust 侧永远与 JSON Schema 保持一致（漂移检测收窄到
//! "zod → schema/*.json" 这一步，见仓库根 README 或 manager/package.json 的 schema:check）。

pub mod artifact_encoding;
pub mod capability;
pub mod cas_sync;
pub mod cow;
pub mod docker_args;
pub mod data_plane;
pub mod framing;
pub mod generated;
/// macOS 本地网络隐私策略（LNP/NECP）自诊断——runner 启动期与 client 侧（`forge debug
/// network` / `forge report` / Iroh 连接失败归因）共用同一份判据。**放在这里不是因为它
/// 属于协议 wire 类型，而是因为 forge-proto 是两个 binary crate 唯一的公共依赖**，
/// 而这个仓库明令禁止同一套判据存在两份实现（漂移时两边会对同一现象给出不同结论，
/// 且没有任何东西会报错）。模块头有完整的 cfg 门控口径说明。
pub mod network_diag;
pub mod control_protocol {
    include!(concat!(env!("OUT_DIR"), "/control_protocol.rs"));

    /// HTTP headers 是 #58 跨严格 JSON DTO 的兼容观察通道；旧端自然忽略未知 header，不能把
    /// 版本字段塞进 register/heartbeat body 再制造一次 deny_unknown_fields 鸡生蛋问题。
    pub const RUNNER_DIGEST_HEADER: &str = "X-Forge-Runner-Control-Protocol-Digest";
    pub const RUNNER_REVISION_HEADER: &str = "X-Forge-Runner-Control-Protocol-Revision";
    pub const RUNNER_MIN_PEER_REVISION_HEADER: &str = "X-Forge-Runner-Control-Min-Peer-Revision";
    pub const MANAGER_DIGEST_HEADER: &str = "X-Forge-Manager-Control-Protocol-Digest";
    pub const MANAGER_REVISION_HEADER: &str = "X-Forge-Manager-Control-Protocol-Revision";
    pub const MANAGER_MIN_PEER_REVISION_HEADER: &str = "X-Forge-Manager-Control-Min-Peer-Revision";

    /// Native v2 与 Docker baseline 使用独立控制合同。所有 native runner/broker header 都必须
    /// 使用 build.rs 从 `schema/_protocol.json.nativeControl` 生成的常量，禁止手写 revision/digest。
    pub const RUNNER_NATIVE_DIGEST_HEADER: &str = "X-Forge-Runner-Native-Control-Protocol-Digest";
    pub const RUNNER_NATIVE_REVISION_HEADER: &str = "X-Forge-Runner-Native-Control-Protocol-Revision";
    pub const RUNNER_NATIVE_MIN_PEER_REVISION_HEADER: &str = "X-Forge-Runner-Native-Control-Min-Peer-Revision";
    pub const MANAGER_NATIVE_DIGEST_HEADER: &str = "X-Forge-Manager-Native-Control-Protocol-Digest";
    pub const MANAGER_NATIVE_REVISION_HEADER: &str = "X-Forge-Manager-Native-Control-Protocol-Revision";
    pub const MANAGER_NATIVE_MIN_PEER_REVISION_HEADER: &str = "X-Forge-Manager-Native-Control-Min-Peer-Revision";

    /// 手写 relay_protocol 不属于 zod/schema 生成链，独立版本化；控制面 digest 不含它。
    /// `TUNNEL_WIRE_VERSION` 由 build.rs 从 schema/_protocol.json 生成，不能在 Rust 手写第二份。
    pub const RUNNER_TUNNEL_WIRE_VERSION_HEADER: &str = "X-Forge-Runner-Tunnel-Wire-Version";
    pub const MANAGER_TUNNEL_WIRE_VERSION_HEADER: &str = "X-Forge-Manager-Tunnel-Wire-Version";

    /// #74：runner 用 header 上报自己实现的 per-job capability 集合（逗号分隔的能力名）。
    /// 同样走 header 而非 JSON body——新增能力不能靠改 body 结构协商，否则又会撞上
    /// `deny_unknown_fields` 的鸡生蛋问题。能力名集合由 `CONTROL_CAPABILITIES`（build.rs 生成）
    /// 提供，不在 Rust 手写第二份。
    pub const RUNNER_CAPABILITIES_HEADER: &str = "X-Forge-Runner-Capabilities";

    /// D 档 T05：runner 用 header 上报 optional capability 的 digest（base64url(JSON)，形如
    /// `{"iroh-data-v1":"sha256:..."}`）。与 `RUNNER_CAPABILITIES_HEADER`（能力名）配套——
    /// optional capability 多一个 digest 维度（名在 capabilities 里、digest 在这里），per-job
    /// capability 只有名没有 digest。base64url 避免 JSON 里的逗号/冒号在 header 里转义。
    pub const RUNNER_CAPABILITY_DIGESTS_HEADER: &str = "X-Forge-Runner-Capability-Digests";

    /// D 档 T01：按能力名查 optional capability digest（13-01 §3.2，optional 与 baseline 分开
    /// digest）。`iroh-data-v1` 是第一个 optional 能力，表示 runner 实现了 Iroh 数据面；runner
    /// 用它声明自己支持（T05 接 header 上报），Manager 只在 Iroh 路径上校验该 digest。常量由
    /// build.rs 从 schema/_protocol.json 生成，不能在这里手写第二份。
    pub fn optional_capability_digest(name: &str) -> Option<&'static str> {
        OPTIONAL_CAPABILITIES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, d)| *d)
    }
}
pub mod numeric;
pub mod plugin_runtime;
pub mod pods_cache;
pub mod relay_protocol;
pub mod semantics;
/// T5 复核修复（team-lead 2026-09-10 实测发现）：`TELEMETRY_MAX_SAMPLES_PER_BATCH` 现场从
/// `schema/TelemetrySamplesRequest.json` 生成，与 manager 侧的 `MAX_TELEMETRY_SAMPLES_PER_BATCH`
/// 同源——之前 runner 侧手写了一份字面量副本，漂移方向不对称（manager 调小时 wire 会拒整批
/// 样本，Rust 侧编译期断言比较的是两个 Rust 手写常量，永远不会红），见 build.rs 里
/// `read_telemetry_max_samples_per_batch` 的完整说明。
pub mod telemetry_limits {
    include!(concat!(env!("OUT_DIR"), "/telemetry_limits.rs"));
}
