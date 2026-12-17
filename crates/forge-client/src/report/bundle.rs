//! 打包 `forge report` 要上传的 gzip 包：`client.log`（可能被截断）+ `meta.json` +
//! 工程 `.forge/config.toml`（找得到才带）+ `.forge/range-probe-cache.json`（存在才带）+
//! `baseline-files.json`（`.forge/outputs/` 下每个文件的 sha256+大小）。**不打产物本身、
//! 不打源码**——team-lead 明确的边界，产物已经在 runner/manager 那一侧能查到，报告只是
//! "客户端这一侧发生了什么"的诊断信息。
//!
//! **不脱敏**：project token、代理密码这类敏感信息会原样出现在 `client.log`/`config.toml`
//! 里——这是用户明确要求、已知悉接受的取舍（内部系统，脱敏反而妨碍定位），不在这里自作主张
//! 加一层过滤。

use std::io::Write;

use anyhow::{Context, Result};
use flate2::Compression;
use flate2::write::GzEncoder;

use super::meta::ReportMeta;

/// 接口契约的服务端单份上限（`POST /v1/reports` 413 `REPORT_TOO_LARGE`）。客户端在这个数字
/// 以内才提交，超了本地先截断——不是"试一下超没超"，是主动避免打一次注定 413 的请求。
pub const SERVER_MAX_BYTES: u64 = 200 * 1024 * 1024;

pub struct BaselineFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl serde::Serialize for BaselineFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("BaselineFile", 3)?;
        s.serialize_field("name", &self.name)?;
        s.serialize_field("size", &self.size)?;
        s.serialize_field("sha256", &self.sha256)?;
        s.end()
    }
}

pub struct ReportInputs {
    pub log_bytes: Vec<u8>,
    /// 这个 job 的完整诊断历史——**可能不止一条**：一个 job 常常被好几个独立进程先后碰过
    /// （先 `forge run`，隔很久再单独 `forge pull <jobId>` 排查差量问题），`cli/report.rs`
    /// 用 `report::meta::load_all_invocations` 把它们全部收集起来再传进来，这里不做任何
    /// 挑选/丢弃——2026-08-27 QA 提前设计评审明确要求"必须能收进这个 jobId 的所有相关调用，
    /// 不只是最近一次进程"。
    pub invocations: Vec<ReportMeta>,
    /// 本机 → manager/relay 连通性自诊断的结论文本（macOS 本地网络隐私策略 LNP 排查用）。
    ///
    /// **这一段由调用方（`cli/report.rs`）在打包前尽力而为地跑一次并渲染好**，这里只负责装进
    /// 包里——`bundle` 层的职责是"打包"，它不该自己去发网络请求（否则单测也得跟着上网络）。
    /// 三种情形都有如实文本、**没有空串**：探测出了结论 / 本平台不支持这项诊断 / 诊断没跑成
    /// （见 `network::diagnostics::render_diagnosis`）。空串只可能来自更早版本打出来的旧包
    /// （读回侧 `#[serde(default)]`）。
    ///
    /// 为什么值得占一个字段：`forge report` 存在的理由是"排查者不用远程访问用户机器"，而
    /// LNP 这类故障的形态恰好是**所有表面指标都正常**——日志里看不出、job 也未必失败。把
    /// 这台机器当时的连通性结论随包带上，排查者拿到的才是完整现场。
    pub network_diagnosis: String,
    pub config_toml: Option<Vec<u8>>,
    pub range_probe_cache: Option<Vec<u8>>,
    pub baseline_files: Vec<BaselineFile>,
}

/// **`client.log` 不含终端上 `println!`/`eprintln!` 打印出来的那些内容**——它只是全部
/// `tracing` 事件的完整记录（DEBUG 起步、不受 `RUST_LOG` 门控），跟"终端转录"是两回事。
/// 这条边界写死在这里、打进每一份报告的 `meta.json` 里，**是 team-lead 明确要求的**：
/// 不能只在源码注释里说清楚，拿到包的人（可能压根没看过 `clientlog.rs` 的源码）也得看得到，
/// 否则会误以为这就是全部输出。
///
/// ⚠️ **2026-08-27 QA 真机排查后改过一次措辞，别再写回上一版**：上一版说"进度提示、
/// ✓ 同步完成这类都不在"，但 QA 实测一次真实构建失败后发现——**关键的"结果层"信息
/// （最终成功/失败判定）当时确实不在，这不该是"已知边界"，是真缺口**，已经补成
/// `tracing::info!`/`warn!`（`cli/run.rs` 的 `outcome=succeeded/failed/canceled`）。
/// 产物文件名/本地落盘路径/sha256 校验结论（`cli/pull.rs`，impl-delta 独占文件）是否
/// 已经补上，以这次找到的日志实际内容为准——这条常量不替 `pull.rs` 打包票。
const CLIENT_LOG_CAVEAT: &str = "client.log 是完整的 tracing 事件记录（不受 RUST_LOG 门控），已经包含远端构建的最终成功/失败判定（outcome 字段）；但仍然不含终端上纯 println!/eprintln! 打印、且还没有对应 tracing 事件的内容——如果找不到某句终端提示（比如产物文件名/落盘路径/sha256 结论），先确认它是否已经有对应的 tracing 事件，不代表这份日志本身有问题。";

/// 打进包里的 `meta.json`——`invocations` 原样透传，`in_progress`/`generated_at_ms` 是
/// 打包时算出来的派生信息，省得排查者自己在一堆 invocation 记录里推断。
#[derive(serde::Serialize)]
struct BundleMeta<'a> {
    invocations: &'a [ReportMeta],
    /// **这是进行中构建的快照**——QA 明确要求的标注：如果这个 job 的 `run` 记录还没有
    /// `exit_code`（要么还在跑、要么进程中途被杀——报告本身分不清这两种，都算"进行中"），
    /// 排查者不该把这份报告误判成"已经跑完、这就是最终结果"。
    in_progress: bool,
    generated_at_ms: u64,
    client_log_caveat: &'static str,
    network_diagnosis: &'a str,
}

/// [`BundleMeta`] 的读回版本——写的时候 `invocations` 是借用（打包时数据本来就在调用方
/// 手里，不用复制一份），读的时候是从 gzip 包里反序列化出来的，天然是拥有所有权的。字段
/// 名/形状必须跟 `BundleMeta` 保持一致（没有 `#[serde(rename)]`，字段名即 JSON key）。
#[derive(Debug, serde::Deserialize)]
pub struct BundleMetaOwned {
    pub invocations: Vec<ReportMeta>,
    pub in_progress: bool,
    #[allow(dead_code)] // 目前展示层还用不上生成时间，保留字段不强行消费
    pub generated_at_ms: u64,
    #[allow(dead_code)] // caveat 文本已经在 CLI 的固定提示里说过一遍，展示层不重复打印
    pub client_log_caveat: String,
    /// `network_diagnosis`（见 [`ReportInputs`] 与 [`BundleMeta`]）。
    ///
    /// 🔴 `#[serde(default)]` **不是可选的**：这个字段是**读侧后加的**，而读侧的输入是**别人
    /// 在更早版本上传的历史报告**——没有 default 的话，新 client 读一份旧包会因为"缺字段"
    /// 直接解析失败，`forge logs --client/--report` 对**所有已经传上来的报告**当场失效，而
    /// 那些报告恰恰是"故障已经发生、要看现场"时唯一的材料（§90：一个双向契约只测一向时，
    /// 对另一向的破坏是零信号的——这里写侧永远非空，只有读侧的旧输入才会是空的）。
    /// 空串的含义只有一个：**这份报告是更早版本打的，当时没有这个字段**，不是"诊断结论为空"。
    #[serde(default)]
    pub network_diagnosis: String,
}

/// `cli/report.rs` 在上传前也要知道这个结果，好在终端上额外提醒一句——公开给它复用，
/// 不重新在两个地方各写一遍同一条判断逻辑。
pub fn is_in_progress(invocations: &[ReportMeta]) -> bool {
    invocations
        .iter()
        .any(|m| m.subcommand == "run" && m.exit_code.is_none())
}

/// 打包 + gzip；日志正文超限时反复对半截断直到落在 [`SERVER_MAX_BYTES`] 以内。
///
/// **明确标注截断，不静默丢内容**（team-lead 原话）：被截掉的那部分不是凭空消失，
/// `client.log` 正文开头会有一行"已截断前 N 字节"的说明，返回值的 `bool` 也告诉调用方
/// 要不要在终端上额外提醒一句。
///
/// 只截 `client.log` 一项——`meta.json`/`config.toml`/`range-probe-cache.json`/
/// `baseline-files.json` 都是 KB 级结构化数据，真正可能撑爆 200MB 上限的只有日志正文
/// （长时间构建刷屏式输出），没有理由对着几 KB 的结构化数据做同样的截断判断。
pub fn build_gzip(inputs: ReportInputs) -> Result<(Vec<u8>, bool)> {
    build_gzip_with_limit(inputs, SERVER_MAX_BYTES)
}

/// `build_gzip` 的可注入上限版本——测试用一个远小于 200MB 的上限跑通"确实超限 → 反复
/// 截断 → 落到限内 → 明确标注"这条完整路径，不用真的在测试里搬动几百 MB 数据（慢、还
/// 占内存）。生产路径只有 `build_gzip` 一个入口，永远传 [`SERVER_MAX_BYTES`]。
fn build_gzip_with_limit(mut inputs: ReportInputs, max_bytes: u64) -> Result<(Vec<u8>, bool)> {
    let mut truncated_from = None;
    loop {
        let gz = build_once(&inputs, truncated_from)?;
        if (gz.len() as u64) <= max_bytes || inputs.log_bytes.is_empty() {
            return Ok((gz, truncated_from.is_some()));
        }
        let original_len = truncated_from.unwrap_or(inputs.log_bytes.len());
        let keep = inputs.log_bytes.len() / 2;
        let idx = inputs.log_bytes.len() - keep;
        // 🔴 2026-08-27 QA 真机复现的真实事故：这里曾经"只要找到换行符就采信，不管它离
        // 目标切割点多远"。真实场景（shell `... | base64 >> logfile` 追加）是"一大段内容
        // 完全没有内部换行，只有命令自己输出末尾那一个 `\n`"——那个换行离目标切割点（这里，
        // 缓冲区中点附近）极远，几乎就在缓冲区末尾。旧实现找到它就直接采信，把 `cut_at`
        // 算成"几乎是整个缓冲区末尾"，`drain(0..cut_at)` 就把几乎全部内容都删了：382MB 日志
        // 截断后 client.log 只剩 159 字节（刚好是截断说明本身，正文全空），而文案却写着
        // "已截断……只保留末尾这部分"——**说了但说错了，比不说更误导排查者**。
        //
        // 🔴 **单纯限制搜索窗口不够**——我第一版修复就是只加了个固定窗口（64KiB），确实能
        // 挡住"一次性"的孤立换行符，但这个循环会反复对半砍：缓冲区越砍越小，`idx` 和那个
        // 孤立换行符之间的距离也跟着越来越近，砍到足够小的某一轮，原本"远在窗口外"的换行符
        // 会重新落进固定大小的窗口——bug 原样复现，只是往后拖了几轮。窗口只能防住"搜索"，
        // 防不住"结果"。
        //
        // 真正的不变量应该钉在**结果**上，不是搜索距离上：贴着换行符切出来的保留量，不能
        // 比直接按字节数切的保留量（`keep`）少太多——不管是第几轮、缓冲区当时多大，这条
        // 判断永远成立。窗口（`LINE_BOUNDARY_SEARCH_WINDOW`）继续保留，只是为了避免真的
        // 扫描几百 MB 找一个根本不存在的换行符（性能考虑），正确性靠下面这行 `retained * 2
        // >= keep` 兜底，不靠窗口大小。
        let candidate = find_line_boundary(&inputs.log_bytes, idx, LINE_BOUNDARY_SEARCH_WINDOW);
        let retained_if_candidate = inputs.log_bytes.len().saturating_sub(candidate);
        let cut_at = if candidate != 0 && retained_if_candidate * 2 >= keep {
            candidate
        } else {
            0
        };
        if cut_at == 0 {
            // 没找到换行、或者找到的那个换行会让保留量骤降（离目标位置太远，不值得信）——
            // 直接按字节数砍一半，总比为了对齐换行符而清空整个缓冲区强。`client.log` 本来
            // 就是尽力而为的诊断材料，不是必须逐行完整的记录。
            inputs.log_bytes.drain(0..keep.max(1));
        } else {
            inputs.log_bytes.drain(0..cut_at);
        }
        truncated_from = Some(original_len);
    }
}

/// [`find_line_boundary`] 的搜索窗口上限——64 KiB，远超真实单行日志的长度（tracing 一行
/// 通常几十到几百字节，即使一条巨长的结构化事件也很少到 KB 级）。**这只是性能上限，不是
/// 正确性保证**——真正防止"采信一个离目标切割点极远的孤立换行符"的是调用点那句
/// `retained_if_candidate * 2 >= keep` 检查，窗口太大或太小都不会让那句检查失效，见调用点
/// 的事故说明（第一版只靠窗口修，被同一个 bug 换个缓冲区大小重新绕过去了）。
const LINE_BOUNDARY_SEARCH_WINDOW: usize = 64 * 1024;

/// 从 `idx` 往后、最多 `max_scan` 字节的窗口内找换行符，返回换行符之后的位置。**只负责
/// "找不找得到"，不负责"找到的这个值得不得得信"**——那部分校验在调用点（见其文档注释里
/// 2026-08-27 事故的完整说明），这里窗口只是性能上限，不是正确性保证。
fn find_line_boundary(bytes: &[u8], idx: usize, max_scan: usize) -> usize {
    let end = bytes.len().min(idx.saturating_add(max_scan));
    let mut i = idx;
    while i < end && bytes[i] != b'\n' {
        i += 1;
    }
    if i < end { i + 1 } else { 0 }
}

fn build_once(inputs: &ReportInputs, truncated_from: Option<usize>) -> Result<Vec<u8>> {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);

        let mut log_body = Vec::new();
        if let Some(original_len) = truncated_from {
            log_body.extend_from_slice(
                format!(
                    "⚠ 日志过大（原始 {}），已截断前面的内容，只保留末尾这部分——上传前的包体超过了服务端 {} 单份上限\n\n",
                    crate::format::format_bytes(original_len as u64),
                    crate::format::format_bytes(SERVER_MAX_BYTES),
                )
                .as_bytes(),
            );
        }
        log_body.extend_from_slice(&inputs.log_bytes);
        append_file(&mut builder, "client.log", &log_body)?;

        let bundle_meta = BundleMeta {
            invocations: &inputs.invocations,
            in_progress: is_in_progress(&inputs.invocations),
            generated_at_ms: unix_millis(),
            client_log_caveat: CLIENT_LOG_CAVEAT,
            network_diagnosis: &inputs.network_diagnosis,
        };
        let meta_json = serde_json::to_vec_pretty(&bundle_meta).context("序列化 meta.json 失败")?;
        append_file(&mut builder, "meta.json", &meta_json)?;

        if let Some(cfg) = &inputs.config_toml {
            append_file(&mut builder, "config.toml", cfg)?;
        }
        if let Some(cache) = &inputs.range_probe_cache {
            append_file(&mut builder, "range-probe-cache.json", cache)?;
        }
        let baseline_json = serde_json::to_vec_pretty(&inputs.baseline_files).context("序列化 baseline-files.json 失败")?;
        append_file(&mut builder, "baseline-files.json", &baseline_json)?;

        builder.finish().context("完成 tar 打包失败")?;
    }

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&tar_bytes).context("gzip 压缩失败")?;
    encoder.finish().context("完成 gzip 压缩失败")
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn append_file(builder: &mut tar::Builder<&mut Vec<u8>>, name: &str, content: &[u8]) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, name, content)
        .with_context(|| format!("写入 tar 条目 {name} 失败"))
}

/// `forge logs <jobId> --client` 用：从下载回来的 gzip 报告包里把 `client.log` 抠出来。
pub fn extract_client_log(gzip_bytes: &[u8]) -> Result<String> {
    let decoder = flate2::read::GzDecoder::new(gzip_bytes);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries().context("读取报告包失败")? {
        let mut entry = entry.context("读取报告包条目失败")?;
        let is_client_log = entry
            .path()
            .context("读取 tar 条目路径失败")?
            .to_string_lossy()
            == "client.log";
        if is_client_log {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut entry, &mut buf).context("读取 client.log 失败")?;
            return Ok(buf);
        }
    }
    anyhow::bail!("报告包里没有 client.log（可能是一份损坏或格式不对的报告）")
}

/// 🔴 2026-08-28 team-lead 真机踩坑发现的缺口：`stage_timings`/`sync` 这些结构化数据早就
/// 打进了每一份报告的 `meta.json`（`build_gzip` 一直都在写），但 `forge logs --client`/
/// `--report` 只抠 `client.log` 展示，从来没有读过 `meta.json`——**数据一直都在，只是没
/// 显示出来**。team-lead 亲身经历：只看得到"构建最终判定：失败"，看不到 `build_ms:1386`
/// （构建其实跑完了）和 `pull_ms:null`（卡在拉产物），**把排查方向判反了**。这个函数是
/// 补上"读取侧"的那一半，不改采集。
pub fn extract_meta(gzip_bytes: &[u8]) -> Result<BundleMetaOwned> {
    let decoder = flate2::read::GzDecoder::new(gzip_bytes);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries().context("读取报告包失败")? {
        let mut entry = entry.context("读取报告包条目失败")?;
        let is_meta = entry
            .path()
            .context("读取 tar 条目路径失败")?
            .to_string_lossy()
            == "meta.json";
        if is_meta {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut entry, &mut buf).context("读取 meta.json 失败")?;
            return serde_json::from_str(&buf).context("解析 meta.json 失败");
        }
    }
    anyhow::bail!("报告包里没有 meta.json（可能是一份损坏或格式不对的报告）")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::meta::ReportMeta;

    fn sample_meta() -> ReportMeta {
        ReportMeta { subcommand: "run".to_string(), exit_code: Some(0), ..Default::default() }
    }

    fn extract_meta_json(gzip_bytes: &[u8]) -> serde_json::Value {
        let decoder = flate2::read::GzDecoder::new(gzip_bytes);
        let mut archive = tar::Archive::new(decoder);
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == "meta.json" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut entry, &mut buf).unwrap();
                return serde_json::from_str(&buf).unwrap();
            }
        }
        panic!("包里没有 meta.json");
    }

    /// 【任务本体】QA 挖出的场景：一个 job 可能被好几个独立进程碰过——`build_gzip` 必须原样
    /// 把 `ReportInputs::invocations` 里的每一条都打进 `meta.json`，不能因为"只有一个 meta
    /// 字段"这种旧假设丢掉除第一条/最后一条之外的记录。
    #[test]
    fn build_gzip_preserves_every_invocation_in_the_bundled_meta_json() {
        let run_invocation = ReportMeta { invocation_id: "sess_1_100".to_string(), subcommand: "run".to_string(), exit_code: Some(0), ..Default::default() };
        let pull_invocation = ReportMeta { invocation_id: "sess_2_200".to_string(), subcommand: "pull".to_string(), exit_code: Some(0), ..Default::default() };
        let inputs = ReportInputs {
            log_bytes: b"log\n".to_vec(),
            invocations: vec![run_invocation, pull_invocation],
            config_toml: None,
            range_probe_cache: None,
            network_diagnosis: String::new(), baseline_files: vec![],
        };
        let (gz, _truncated) = build_gzip(inputs).unwrap();
        let meta = extract_meta_json(&gz);
        let invocations = meta["invocations"].as_array().expect("invocations 应该是数组");
        assert_eq!(invocations.len(), 2, "两条独立进程的记录都应该原样保留在打包结果里");
    }

    /// 【任务本体，2026-08-28 team-lead 真机踩坑】`extract_meta` 是"读取侧"补的那一半——
    /// 数据（`stage_timings`/`sync` 等）一直都在 `meta.json` 里，之前只是没有类型化的读取
    /// 入口。这条测试锁住往返：build_gzip 写进去的结构化字段，extract_meta 必须原样读回来，
    /// 包括 `None` 字段（`queue_wait_ms` 等）——不能在往返过程中把 `null` 悄悄变成别的值。
    #[test]
    fn extract_meta_round_trips_stage_timings_and_sync_including_null_fields() {
        let meta = ReportMeta {
            invocation_id: "sess_1_100".to_string(),
            subcommand: "run".to_string(),
            exit_code: Some(1),
            sync: Some(crate::report::meta::SyncStageMeta { mode: Some("full".to_string()), files: Some(3), bytes: Some(4096), elapsed_ms: Some(55) }),
            stage_timings: crate::report::meta::StageTimings { queue_wait_ms: None, sync_ms: Some(55), build_ms: Some(1386), pull_ms: None },
            ..Default::default()
        };
        let inputs = ReportInputs { log_bytes: b"log\n".to_vec(), invocations: vec![meta], config_toml: None, range_probe_cache: None, network_diagnosis: String::new(), baseline_files: vec![] };
        let (gz, _truncated) = build_gzip(inputs).unwrap();

        let parsed = extract_meta(&gz).expect("应该能解析出 BundleMetaOwned");
        assert_eq!(parsed.invocations.len(), 1);
        let inv = &parsed.invocations[0];
        assert_eq!(inv.exit_code, Some(1));
        assert_eq!(inv.stage_timings.queue_wait_ms, None, "None 字段应该原样读回 None，不能悄悄变成 Some(0) 之类的值");
        assert_eq!(inv.stage_timings.sync_ms, Some(55));
        assert_eq!(inv.stage_timings.build_ms, Some(1386));
        assert_eq!(inv.stage_timings.pull_ms, None);
        let sync = inv.sync.as_ref().expect("sync 字段应该被保留");
        assert_eq!(sync.mode.as_deref(), Some("full"));
        assert_eq!(sync.files, Some(3));
        assert_eq!(sync.bytes, Some(4096));
    }

    /// `in_progress`：`run` 记录还没有 `exit_code` 时应该标 `true`（构建可能还在跑，也可能
    /// 进程中途被杀——报告分不清，都算"进行中"，不能让排查者误判成"这就是最终结果"）；
    /// 有 `exit_code` 时应该是 `false`。
    #[test]
    fn build_gzip_marks_in_progress_when_run_invocation_has_no_exit_code_yet() {
        let still_running = ReportMeta { invocation_id: "sess_1_100".to_string(), subcommand: "run".to_string(), exit_code: None, ..Default::default() };
        let inputs = ReportInputs { log_bytes: Vec::new(), invocations: vec![still_running], config_toml: None, range_probe_cache: None, network_diagnosis: String::new(), baseline_files: vec![] };
        let (gz, _truncated) = build_gzip(inputs).unwrap();
        assert_eq!(extract_meta_json(&gz)["in_progress"], serde_json::json!(true));

        let finished = ReportMeta { invocation_id: "sess_1_100".to_string(), subcommand: "run".to_string(), exit_code: Some(0), ..Default::default() };
        let inputs = ReportInputs { log_bytes: Vec::new(), invocations: vec![finished], config_toml: None, range_probe_cache: None, network_diagnosis: String::new(), baseline_files: vec![] };
        let (gz, _truncated) = build_gzip(inputs).unwrap();
        assert_eq!(extract_meta_json(&gz)["in_progress"], serde_json::json!(false));
    }

    /// 【任务本体】team-lead 明确要求："不 tee 终端 stdout/stderr"这条边界不能只留在源码
    /// 注释里——拿到报告的人得在包里就看得到。反证：删掉 `client_log_caveat` 字段会让这条
    /// 测试失败。
    #[test]
    fn build_gzip_includes_a_caveat_that_client_log_excludes_terminal_stdout() {
        let inputs = ReportInputs { log_bytes: Vec::new(), invocations: vec![sample_meta()], config_toml: None, range_probe_cache: None, network_diagnosis: String::new(), baseline_files: vec![] };
        let (gz, _truncated) = build_gzip(inputs).unwrap();
        let caveat = extract_meta_json(&gz)["client_log_caveat"].as_str().expect("应该有 client_log_caveat 字段").to_string();
        assert!(caveat.contains("println") && caveat.contains("eprintln"), "说明文字必须点名 println!/eprintln! 没有被收录，不能只是一句模糊的免责声明: {caveat}");
    }

    #[test]
    fn build_gzip_round_trips_small_log_without_truncation() {
        let inputs = ReportInputs {
            log_bytes: b"line one\nline two\n".to_vec(),
            invocations: vec![sample_meta()],
            config_toml: Some(b"name = \"x\"\n".to_vec()),
            range_probe_cache: None,
            network_diagnosis: String::new(), baseline_files: vec![],
        };
        let (gz, truncated) = build_gzip(inputs).expect("小日志不应该失败");
        assert!(!truncated, "小日志不该被截断");
        let log = extract_client_log(&gz).expect("应该能抠出 client.log");
        assert_eq!(log, "line one\nline two\n");
    }

    /// 【反证】把截断循环去掉，这条测试会失败——用 `build_gzip_with_limit` 注入一个远小于
    /// 200MB 的上限，走通"确实超限 → 反复截断 → 落到限内 → 明确标注"这条完整路径，不用真的
    /// 在测试里搬动几百 MB 数据（慢、还占内存；生产路径只有 `build_gzip` 一个入口，永远传
    /// 真实的 [`SERVER_MAX_BYTES`]，这里注入小上限只是测试手段）。
    #[test]
    fn build_gzip_marks_truncation_when_it_actually_truncates() {
        // 不可压缩的伪随机数据（gzip 压不下去），确保"包体超限"是真的超限，不是巧合压没了。
        let big = vec_of_pseudo_random_bytes(200_000);
        let mut log_bytes = Vec::new();
        // 按行切开，保证 `find_line_boundary` 找得到换行符。
        for chunk in big.chunks(120) {
            log_bytes.extend_from_slice(chunk);
            log_bytes.push(b'\n');
        }
        let inputs = ReportInputs {
            log_bytes,
            invocations: vec![sample_meta()],
            config_toml: None,
            range_probe_cache: None,
            network_diagnosis: String::new(), baseline_files: vec![],
        };
        // 8KiB：远小于初始包体（数百 KB 级不可压缩数据），也留了足够余量盖过"日志被砍到
        // 几乎为空"时 tar/gzip 固定开销（meta.json + tar 头 + 结尾块）的下限，避免测试在
        // 这条边界上偶发抖动。
        let limit = 8_192u64;
        let (gz, truncated) = build_gzip_with_limit(inputs, limit).expect("超限日志应该被截断后成功打包，不是报错");
        assert!(truncated, "超过上限的日志应该被标记为已截断");
        assert!(
            (gz.len() as u64) <= limit,
            "截断之后的包体仍然应该落在注入的上限以内: {} bytes",
            gz.len()
        );
        let log = extract_client_log(&gz).expect("应该能抠出 client.log");
        assert!(log.starts_with("⚠ 日志过大"), "截断后的 client.log 开头应该明确标注截断，不能静默丢内容");
    }

    /// 【任务本体，2026-08-27 QA 真机复现的真实事故】上面那条测试没抓住这个 bug——它每
    /// 120 字节就插一个换行，`find_line_boundary` 永远能就近找到边界。真实场景（shell
    /// `... | base64 >> logfile` 追加）是**一整行几百 MB 没有任何内部换行，只有 base64
    /// 命令自己输出末尾那一个 `\n`**——这个换行离目标切割点（缓冲区中点附近）极远，几乎
    /// 就在缓冲区末尾。`find_line_boundary` 不加限制地一路扫过去会找到它，把 `cut_at` 算成
    /// "几乎是整个缓冲区末尾"，`drain(0..cut_at)` 就把几乎全部内容都删了——QA 真机复现：
    /// 382MB 日志截断后上传的包里 `client.log` 只剩 159 字节（刚好是截断说明本身的长度，
    /// 正文一个字节都没有），而文案却写着"已截断……只保留末尾这部分"——**说了但说错了**。
    #[test]
    fn build_gzip_does_not_collapse_content_when_the_only_newline_is_far_from_the_cut_point() {
        // 不可压缩、不含任何 `\n`（`vec_of_pseudo_random_bytes` 已经限制在可打印 ASCII，
        // 天然不含 0x0A）——只在最末尾补一个换行符，精确复刻"shell base64 命令输出末尾带
        // 一个 \n，中间没有任何其它换行"这个结构。
        let mut body = vec_of_pseudo_random_bytes(400_000);
        body.push(b'\n');
        let inputs = ReportInputs {
            log_bytes: body,
            invocations: vec![sample_meta()],
            config_toml: None,
            range_probe_cache: None,
            network_diagnosis: String::new(), baseline_files: vec![],
        };
        let limit = 8_192u64;
        let (gz, truncated) = build_gzip_with_limit(inputs, limit).expect("超限日志应该被截断后成功打包，不是报错");
        assert!(truncated, "超过上限的日志应该被标记为已截断");
        let log = extract_client_log(&gz).expect("应该能抠出 client.log");
        // 反证：撤掉修复（把 find_line_boundary 的搜索窗口去掉，恢复成一路扫到底）会让这里
        // 变成 0——正文被整个清空，只剩截断说明本身。这条断言就是判据本身：文案说"保留了
        // 末尾这部分"，正文长度就必须 > 0，不能是空话。
        let banner_end = log.find("\n\n").map(|i| i + 2).unwrap_or(0);
        let body_len = log.len() - banner_end;
        assert!(body_len > 0, "截断说明后面必须真的还有日志正文，不能是「说保留了、实际全空」: 正文长度={body_len}, 完整长度={}", log.len());
    }

    /// 日志本身已经很小（塞进 `meta.json`/其它固定开销后包体仍然超限）时，截断循环应该在
    /// `log_bytes` 被掏空后停下来——不能因为"截了也不够"就死循环。这不是生产会真实撞到的
    /// 场景（`meta.json` 远小于 200MB），但循环本身的终止条件必须对这种极端输入也成立。
    #[test]
    fn build_gzip_stops_when_log_is_empty_even_if_still_over_limit() {
        let inputs = ReportInputs {
            log_bytes: Vec::new(),
            invocations: vec![sample_meta()],
            config_toml: None,
            range_probe_cache: None,
            network_diagnosis: String::new(), baseline_files: vec![],
        };
        let (_gz, truncated) = build_gzip_with_limit(inputs, 1).expect("日志已空时应该直接返回，不是死循环");
        assert!(!truncated, "本来就没有日志正文，不存在\"截断\"这回事");
    }

    #[test]
    fn find_line_boundary_returns_position_after_newline() {
        let bytes = b"abc\ndef\nghi";
        assert_eq!(find_line_boundary(bytes, 0, 100), 4, "应该跳到第一个换行符之后");
        assert_eq!(find_line_boundary(bytes, 4, 100), 8, "应该跳到第二个换行符之后");
    }

    #[test]
    fn find_line_boundary_returns_zero_when_no_newline_found() {
        let bytes = b"no newline here";
        assert_eq!(find_line_boundary(bytes, 0, 100), 0, "找不到换行符时应该返回 0，让调用方走字节数兜底");
    }

    /// 【任务本体，反证】这是这次事故的根因单元——换行符确实存在，但离 `idx` 很远（超出
    /// 窗口）：不设窗口限制时旧实现会一路扫到它，返回一个几乎等于 `bytes.len()` 的值。
    /// 撤掉 `max_scan` 限制（改回无限制地扫到底）会让这条测试失败。
    #[test]
    fn find_line_boundary_ignores_a_newline_that_is_far_outside_the_search_window() {
        let mut bytes = vec![b'x'; 1000];
        bytes.push(b'\n'); // 唯一的换行符，在最末尾——远超下面给的窗口
        assert_eq!(
            find_line_boundary(&bytes, 0, 100),
            0,
            "换行符在窗口之外时应该视为「没找到」，不能采信一个离目标位置极远的换行符"
        );
    }

    #[test]
    fn find_line_boundary_finds_a_newline_within_the_window_even_if_not_the_first_byte() {
        let mut bytes = vec![b'x'; 50];
        bytes.push(b'\n');
        bytes.extend(vec![b'y'; 50]);
        assert_eq!(
            find_line_boundary(&bytes, 0, 100),
            51,
            "窗口内的换行符应该正常被采信，窗口本身不该让正常场景也失效"
        );
    }

    /// 【任务本体】`network_diagnosis` 必须原样进 `meta.json`、并被读回侧原样取回——`forge
    /// report` 打包的那条连通性自诊断结论（macOS LNP 排查）就是靠这条链路到达排查者手里的。
    /// 反证：`build_once` 里不写这个字段 ⇒ 读回侧拿到空串/缺字段，这条红。
    #[test]
    fn build_gzip_carries_network_diagnosis_and_reads_it_back() {
        let diagnosis = "LNP 自诊断：全部 2 个 relay 目标启动时 TCP 连接均被内核以 EHOSTUNREACH 拒绝";
        let inputs = ReportInputs {
            log_bytes: b"log\n".to_vec(),
            invocations: vec![sample_meta()],
            network_diagnosis: diagnosis.to_string(),
            config_toml: None,
            range_probe_cache: None,
            baseline_files: vec![],
        };
        let (gz, _truncated) = build_gzip(inputs).unwrap();

        assert_eq!(
            extract_meta_json(&gz)["network_diagnosis"],
            serde_json::json!(diagnosis),
            "结构化侧（排查脚本直接读 meta.json）要能拿到"
        );
        assert_eq!(
            extract_meta(&gz).expect("应该能解析出 BundleMetaOwned").network_diagnosis,
            diagnosis,
            "类型化读回侧（`forge logs --client` 用它展示）也要能拿到"
        );
    }

    /// 【反证，2026-09-14】读侧的输入**不只有本版本打出来的包**——还有别人在更早版本上传的
    /// 历史报告，那些包里的 `meta.json` **没有 `network_diagnosis` 这个键**。手打一份这样的
    /// 包，`extract_meta` 必须照样解析成功（缺字段落成空串），否则升级 client 之后
    /// `forge logs --client/--report` 对**所有已经传上来的报告**当场失效——而那些报告正是
    /// "故障已经发生、要看现场"时唯一的材料。
    ///
    /// 反证：撤掉 `BundleMetaOwned::network_diagnosis` 上的 `#[serde(default)]` 会让这条红
    /// （报 "missing field"）。注意这份手打包**必须包含其余全部字段**，否则这条测试会红在
    /// 别的字段上、"是不是 default 生效"这个问题根本没被问到（§107 的"红在别的断言上"）。
    #[test]
    fn extract_meta_still_reads_bundles_from_older_clients_that_lack_network_diagnosis() {
        let old_meta = serde_json::json!({
            "invocations": [],
            "in_progress": false,
            "generated_at_ms": 1_700_000_000_000u64,
            "client_log_caveat": "旧版本的说明文字"
        });
        assert!(
            !old_meta.as_object().unwrap().contains_key("network_diagnosis"),
            "这份 fixture 必须真的缺那个键，否则这条测试什么都没验"
        );

        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let body = serde_json::to_vec(&old_meta).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "meta.json", &body[..]).unwrap();
            builder.finish().unwrap();
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        let gz = encoder.finish().unwrap();

        let parsed = extract_meta(&gz).expect("旧版本打的包（缺 network_diagnosis）必须还能解析出 BundleMetaOwned");
        assert_eq!(parsed.network_diagnosis, "", "缺字段时落成空串——它的含义是「这份报告是更早版本打的」，不是「诊断结论为空」");
        assert_eq!(parsed.client_log_caveat, "旧版本的说明文字", "其余字段照常读回，证明失败不是「整包都读不了」");
    }

    #[test]
    fn extract_client_log_errors_clearly_when_entry_missing() {
        // 打一个不含 client.log 的包，验证报错文案而不是 panic。
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "meta.json", &b"{}"[..]).unwrap();
            builder.finish().unwrap();
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        let gz = encoder.finish().unwrap();

        let result = extract_client_log(&gz);
        assert!(result.is_err(), "没有 client.log 条目时应该报错，不是返回空字符串或 panic");
    }

    /// 不用真的引入随机数 crate——一个简单的线性同余生成器足够产出"gzip 压不下去"的数据，
    /// 这是测试的手段不是生产代码，不需要密码学质量的随机性。**限制在可打印 ASCII 范围**
    /// （0x20~0x7E）：`extract_client_log` 用 `read_to_string`，全字节范围的伪随机数据大概率
    /// 不是合法 UTF-8，会让测试因为编码错误失败，而不是验证真正想验证的截断逻辑。
    fn vec_of_pseudo_random_bytes(len: usize) -> Vec<u8> {
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let byte = (state >> 56) as u8;
            out.push(0x20 + (byte % (0x7E - 0x20 + 1)));
        }
        out
    }
}
