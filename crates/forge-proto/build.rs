//! forge-proto build.rs —— 每次 `cargo build` 从仓库根 `schema/*.json`（JSON Schema，
//! 由 manager 的 zod schema 生成）用 typify 现场生成 Rust 类型。
//!
//! 不把生成物提交进仓库：JSON Schema 才是 Rust 侧的真相源，提交生成的 .rs 只会带来
//! 「忘了重新生成」的第二种漂移。协议冻结的漂移检测因此收窄到单一方向——
//! zod → schema/*.json（见 manager/package.json 的 `schema:check`）。
//!
//! 每个 schema/*.json 都用 `$refStrategy: 'none'` 完全内联生成（见
//! manager/scripts/generate-schema.ts），所以这里对每个文件独立开一个 TypeSpace，
//! 不需要处理跨文件 $ref。

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    path::PathBuf,
};

use serde::Deserialize;

use typify::{TypeSpace, TypeSpaceSettings};

#[derive(Deserialize)]
struct SchemaDigest {
    // T01 只消费 digest，schemas 子列表仅作结构校验（解析失败即 build 报错）；name/sha256
    // 会在 T05（runner 能力上报/对账）真正消费，届时移除这里的 allow。
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    sha256: String,
}

#[derive(Deserialize)]
struct OptionalCapabilityManifest {
    // 同上：schemas 仅结构校验，T05 消费。
    #[allow(dead_code)]
    schemas: Vec<SchemaDigest>,
    digest: String,
}

#[derive(Deserialize)]
struct NativeControlProtocolManifest {
    revision: u64,
    #[serde(rename = "minPeerRevision")]
    min_peer_revision: u64,
    digest: String,
}

#[derive(Deserialize)]
struct ControlProtocolManifest {
    revision: u64,
    #[serde(rename = "minPeerRevision")]
    min_peer_revision: u64,
    #[serde(rename = "tunnelWireVersion")]
    tunnel_wire_version: u16,
    #[serde(rename = "dataPlaneWireVersion")]
    data_plane_wire_version: u16,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    #[serde(rename = "optionalCapabilities")]
    optional_capabilities: BTreeMap<String, OptionalCapabilityManifest>,
    #[serde(rename = "nativeControl")]
    native_control: NativeControlProtocolManifest,
    digest: String,
}

fn to_snake_case(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// 🔴 T5 复核（team-lead 2026-09-10 实测发现）：`TelemetrySamplesRequest` 的 `samples`
/// 数组上限——runner 侧本来手写了一份字面量常量跟这个值对齐，配了一条注释"两边独立维护
/// 同一个数字，漂移不会被任何机器检查捕捉到"。那条注释本身就是问题：**漂移方向不对称**
/// ——manager 把这个值调小时，wire 会用新上限拒绝整批样本（`z.array().max(N)` 400），
/// 而 runner 手写的旧值仍然更大，会发出超限的批次，上报 100% 失败；那条编译期断言（比较
/// `SAMPLE_BUFFER_CAPACITY` 和批次上限）比较的是 Rust 侧两个手写字面量，两者永远同步
/// （同一个人同一次改的），**从未真正覆盖到 TS↔Rust 这条会漂移的边**。
/// ⇒ 不再让 Rust 侧手写这个数字——从 `TelemetrySamplesRequest.json` 里 `samples.maxItems`
/// 现场读出来，跟其它协议常量走同一条"每次 `cargo build` 从 schema/*.json 生成"的路径。
/// manager 把这个值改小的那一刻，下一次 `cargo build` 就会用新值，不存在"改小了但 Rust
/// 没跟上"这个状态——漂移窗口从"可能永远不会被发现"收窄到"零"，不是"发现得更快"。
fn read_telemetry_max_samples_per_batch(schema_dir: &std::path::Path) -> u64 {
    let path = schema_dir.join("TelemetrySamplesRequest.json");
    let raw: serde_json::Value = serde_json::from_reader(
        File::open(&path).unwrap_or_else(|e| panic!("打开 {} 失败: {e}", path.display())),
    )
    .unwrap_or_else(|e| panic!("解析 {} 失败: {e}", path.display()));
    raw.pointer("/definitions/TelemetrySamplesRequest/properties/samples/maxItems")
        .unwrap_or_else(|| {
            panic!(
                "{} 里没有 definitions.TelemetrySamplesRequest.properties.samples.maxItems —— \
                 manager/schema/telemetry.ts 的 telemetrySamples.req.samples 是不是丢了 \
                 .max(MAX_TELEMETRY_SAMPLES_PER_BATCH)？",
                path.display()
            )
        })
        .as_u64()
        .unwrap_or_else(|| panic!("{} 的 maxItems 不是一个整数", path.display()))
}

/// 🔴 T5 复核 J-2（team-lead 2026-09-10 裁决，方案 a）：`ageMs` 的上限——真正的防线是
/// runner 本地在转 wire 之前丢弃过旧样本（`telemetry::SampleBuffer::prune_too_old`），
/// 不是 wire schema 的 `.max()`（那个原样保留，只是给非遵守协议 runner 的最后防线，见
/// `manager/schema/telemetry.ts` 里 `MAX_TELEMETRY_AGE_MS` 的完整文档）。这个值同样
/// 现场从 schema 读出，不手写第二份字面量——跟 `TELEMETRY_MAX_SAMPLES_PER_BATCH` 同一条
/// 纪律：manager 把这个值改了，下一次 `cargo build` 就会用新值，不存在"改了但 Rust 侧
/// 本地裁剪的阈值没跟上"这个漂移窗口。
fn read_telemetry_max_age_ms(schema_dir: &std::path::Path) -> u64 {
    let path = schema_dir.join("TelemetrySamplesRequest.json");
    let raw: serde_json::Value = serde_json::from_reader(
        File::open(&path).unwrap_or_else(|e| panic!("打开 {} 失败: {e}", path.display())),
    )
    .unwrap_or_else(|e| panic!("解析 {} 失败: {e}", path.display()));
    raw.pointer("/definitions/TelemetrySamplesRequest/properties/samples/items/properties/ageMs/maximum")
        .unwrap_or_else(|| {
            panic!(
                "{} 里没有 definitions.TelemetrySamplesRequest.properties.samples.items.properties.ageMs.maximum \
                 —— manager/schema/telemetry.ts 的 telemetrySample.ageMs 是不是丢了 .max(MAX_TELEMETRY_AGE_MS)？",
                path.display()
            )
        })
        .as_u64()
        .unwrap_or_else(|| panic!("{} 的 ageMs.maximum 不是一个整数", path.display()))
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let schema_dir = manifest_dir.join("..").join("..").join("schema");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    println!("cargo:rerun-if-changed={}", schema_dir.display());
    let protocol_path = schema_dir.join("_protocol.json");
    println!("cargo:rerun-if-changed={}", protocol_path.display());
    let control_protocol: ControlProtocolManifest = serde_json::from_reader(
        File::open(&protocol_path)
            .unwrap_or_else(|e| panic!("打开 {} 失败: {e}", protocol_path.display())),
    )
    .unwrap_or_else(|e| panic!("解析 {} 失败: {e}", protocol_path.display()));

    let mut entries: Vec<PathBuf> = fs::read_dir(&schema_dir)
        .unwrap_or_else(|e| panic!("无法读取 schema 目录 {}: {e}", schema_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .filter(|p| {
            p.file_stem()
                .is_some_and(|s| s != "_index" && s != "_protocol")
        })
        .collect();
    entries.sort();

    assert!(
        !entries.is_empty(),
        "schema 目录 {} 下没有任何 *.json —— 先在 manager/ 跑 `npm run schema:generate`",
        schema_dir.display()
    );

    let mut modules = Vec::new();

    for path in &entries {
        println!("cargo:rerun-if-changed={}", path.display());

        let schema_name = path.file_stem().unwrap().to_string_lossy().to_string();
        let module_name = to_snake_case(&schema_name);

        let root_schema: schemars::schema::RootSchema = serde_json::from_reader(
            File::open(path).unwrap_or_else(|e| panic!("打开 {} 失败: {e}", path.display())),
        )
        .unwrap_or_else(|e| panic!("解析 {} 失败: {e}", path.display()));

        let mut settings = TypeSpaceSettings::default();
        settings.with_struct_builder(false);
        let mut type_space = TypeSpace::new(&settings);
        type_space
            .add_root_schema(root_schema)
            .unwrap_or_else(|e| panic!("typify 处理 {} 失败: {e}", path.display()));

        let contents = type_space.to_stream().to_string();
        let formatted = syn::parse_file(&contents)
            .map(|f| prettyplease::unparse(&f))
            .unwrap_or(contents);

        let out_file = out_dir.join(format!("{module_name}.rs"));
        fs::write(&out_file, formatted)
            .unwrap_or_else(|e| panic!("写入 {} 失败: {e}", out_file.display()));

        modules.push((module_name, schema_name));
    }

    // 聚合模块：src/generated.rs 里 `include!` 这一个文件。
    let mut agg = String::new();
    agg.push_str("// 本文件由 build.rs 生成，勿手改。\n");
    for (module_name, _schema_name) in &modules {
        agg.push_str(&format!(
            "pub mod {module_name} {{ include!(concat!(env!(\"OUT_DIR\"), \"/{module_name}.rs\")); }}\n"
        ));
    }
    fs::write(out_dir.join("mod.rs"), agg).unwrap();

    // T5 复核修复：见 read_telemetry_max_samples_per_batch 的文档——这个值现场从
    // TelemetrySamplesRequest.json 读出，不是 Rust 侧手写的第二份字面量。
    let telemetry_path = schema_dir.join("TelemetrySamplesRequest.json");
    println!("cargo:rerun-if-changed={}", telemetry_path.display());
    let telemetry_max_samples_per_batch = read_telemetry_max_samples_per_batch(&schema_dir);
    // T5 复核 J-2：见 read_telemetry_max_age_ms 的文档——runner 本地裁剪过旧样本的阈值，
    // 同样现场从 schema 读出。
    let telemetry_max_age_ms = read_telemetry_max_age_ms(&schema_dir);
    fs::write(
        out_dir.join("telemetry_limits.rs"),
        format!(
            "/// 从 schema/TelemetrySamplesRequest.json 的 samples.maxItems 现场生成，\
             与 manager/schema/telemetry.ts 的 MAX_TELEMETRY_SAMPLES_PER_BATCH 同源，\
             不是 Rust 侧手写的第二份字面量（见 build.rs::read_telemetry_max_samples_per_batch）。\n\
             pub const TELEMETRY_MAX_SAMPLES_PER_BATCH: usize = {telemetry_max_samples_per_batch};\n\
             /// 从 schema/TelemetrySamplesRequest.json 的 samples.items.ageMs.maximum 现场生成，\
             与 manager/schema/telemetry.ts 的 MAX_TELEMETRY_AGE_MS 同源。runner 用它在转 wire \
             之前本地丢弃过旧样本（见 telemetry::SampleBuffer::prune_too_old），不是 wire schema \
             那条 `.max()` 的第二份字面量（见 build.rs::read_telemetry_max_age_ms）。\n\
             pub const TELEMETRY_MAX_AGE_MS: u64 = {telemetry_max_age_ms};\n"
        ),
    )
    .unwrap();

    // schema 名字清单，供测试按名遍历（与 manager 的 schema registry 对齐）。
    let names: Vec<String> = modules.iter().map(|(_, n)| n.clone()).collect();
    fs::write(
        out_dir.join("schema_names.rs"),
        format!(
            "pub const SCHEMA_NAMES: &[&str] = &[{}];\n",
            names
                .iter()
                .map(|n| format!("{n:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
    .unwrap();

    fs::write(
        out_dir.join("control_protocol.rs"),
        format!(
            "pub const CONTROL_PROTOCOL_REVISION: u64 = {};\n\
             pub const CONTROL_PROTOCOL_MIN_PEER_REVISION: u64 = {};\n\
             pub const TUNNEL_WIRE_VERSION: u16 = {};\n\
             pub const DATA_PLANE_WIRE_VERSION: u16 = {};\n\
             pub const CONTROL_PROTOCOL_DIGEST: &str = {:?};\n\
             pub const NATIVE_CONTROL_PROTOCOL_REVISION: u64 = {};\n\
             pub const NATIVE_CONTROL_PROTOCOL_MIN_PEER_REVISION: u64 = {};\n\
             pub const NATIVE_CONTROL_PROTOCOL_DIGEST: &str = {:?};\n\
             pub const CONTROL_CAPABILITIES: &[&str] = &[{}];\n\
             pub const OPTIONAL_CAPABILITIES: &[(&str, &str)] = &[{}];\n",
            control_protocol.revision,
            control_protocol.min_peer_revision,
            control_protocol.tunnel_wire_version,
            control_protocol.data_plane_wire_version,
            control_protocol.digest,
            control_protocol.native_control.revision,
            control_protocol.native_control.min_peer_revision,
            control_protocol.native_control.digest,
            control_protocol
                .capabilities
                .iter()
                .map(|c| format!("{c:?}"))
                .collect::<Vec<_>>()
                .join(", "),
            control_protocol
                .optional_capabilities
                .iter()
                .map(|(name, manifest)| format!("({name:?}, {:?})", manifest.digest))
                .collect::<Vec<_>>()
                .join(", "),
        ),
    )
    .unwrap();
}
