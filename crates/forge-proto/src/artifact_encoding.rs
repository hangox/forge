//! 产物编码协商（通用 `zstd` 全量压缩 + `zstd-patch` 差量拉取）的跨端共享常量与纯函数。
//!
//! 放在 `forge-proto` 是因为它是 `forge-runner` 与 `forge-client` 唯一的公共依赖：
//! 环境变量名、HTTP Header 名、算法名、已压缩扩展名白名单、窗口上限与压缩档位等规则
//! 必须在两端保持逐字一致，避免各写一份后悄悄漂移。

/// Client 侧提交构建时通过 `config.env` 声明支持的产物传输编码列表。
pub const FORGE_CLIENT_ARTIFACT_ENCODINGS_ENV: &str = "FORGE_CLIENT_ARTIFACT_ENCODINGS";

/// Runner 侧启动构建进程时注入的环境变量，声明本 Runner 支持的产物传输编码列表。
pub const FORGE_RUNNER_ARTIFACT_ENCODINGS_ENV: &str = "FORGE_RUNNER_ARTIFACT_ENCODINGS";

/// HTTP 请求头：客户端声明可接受的产物编码列表（逗号分隔，例如 `zstd-patch,zstd`）。
pub const HEADER_ACCEPT_ARTIFACT_ENCODING: &str = "x-forge-accept-artifact-encoding";

/// HTTP 请求头：客户端持有的本地基线文件 SHA-256（64 位小写 hex）。
pub const HEADER_BASE_SHA256: &str = "x-forge-base-sha256";

/// HTTP 请求头：客户端解码端可接受的最大 zstd `WindowLog`（64 位目标默认 31）。
pub const HEADER_MAX_WINDOW_LOG: &str = "x-forge-max-window-log";

/// HTTP 响应头：服务端实际采用的编码（`zstd-patch` / `zstd` / `identity`）。
pub const HEADER_ARTIFACT_ENCODING: &str = "x-forge-artifact-encoding";

/// HTTP 响应头（可选）：当服务端未能满足客户端请求的差量/压缩编码时的诊断原因。
pub const HEADER_DELTA_FALLBACK: &str = "x-forge-delta-fallback";

/// 纳入基线存储与 `zstd-patch` 的最小基线体积（1 MiB）。
pub const MIN_PATCH_BASE_BYTES: u64 = 1024 * 1024;

/// `zstd-patch` 基线体积硬上限（1.8 GiB，安全落在 `WindowLog(31)` = 2 GiB 之内，
/// 为跨次构建的头插/偏移错位留出充足窗口余量）。
pub const MAX_PATCH_BASE_BYTES: u64 = 1_800 * 1024 * 1024;

/// `zstd-patch` 压缩档位切换阈值（800 MiB：`<= 800 MiB` 用 level 6，`> 800 MiB` 用 level 3）。
pub const PATCH_LEVEL_THRESHOLD_BYTES: u64 = 800 * 1024 * 1024;

/// `zstd` 全量压缩默认档位（level 3 + 多线程）。
pub const FULL_ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// `zstd-patch` 窗口下限（2^20 = 1 MiB）。
pub const MIN_PATCH_WINDOW_LOG: u8 = 20;

/// `zstd-patch` 窗口上限（2^31 = 2 GiB，仅 64 位目标启用）。
pub const MAX_PATCH_WINDOW_LOG: u8 = 31;

/// 压缩收益门槛：编码后体积必须严格小于原文件的 95%，否则退回 `identity` 避免负优化。
pub const BENEFICIAL_SIZE_PERCENT_THRESHOLD: u64 = 95;

/// 当前编译目标是否支持 `zstd-patch`（大窗口 `WindowLog(31)` 与大文件只读 mmap 需要 64 位地址空间）。
pub const fn supports_zstd_patch() -> bool {
    #[cfg(target_pointer_width = "64")]
    {
        true
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        false
    }
}

/// 当前编译目标允许的最大 zstd 解码窗口对数：
/// - 64 位目标：`31`（2 GiB，覆盖 `MAX_PATCH_BASE_BYTES = 1.8 GiB`）；
/// - 非 64 位（如 32 位）目标：`27`（128 MiB，安全落在 `ZSTD_WINDOWLOG_MAX_32 = 30` 之内，
///   确保 32 位客户端执行普通 `zstd` 全量解码时不会因 `WindowLogMax` 越界报错）。
pub const fn max_supported_window_log() -> u8 {
    #[cfg(target_pointer_width = "64")]
    {
        MAX_PATCH_WINDOW_LOG
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        27
    }
}

/// 当前平台默认声明支持的产物编码列表（64 位 `zstd-patch,zstd`，32 位仅 `zstd`）。
pub const fn default_supported_artifact_encodings() -> &'static str {
    if supports_zstd_patch() {
        "zstd-patch,zstd"
    } else {
        "zstd"
    }
}

/// 产物传输编码方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtifactEncoding {
    Identity,
    Zstd,
    ZstdPatch,
}

impl ArtifactEncoding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Zstd => "zstd",
            Self::ZstdPatch => "zstd-patch",
        }
    }

    pub fn from_wire(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "identity" => Some(Self::Identity),
            "zstd" => Some(Self::Zstd),
            "zstd-patch" => Some(Self::ZstdPatch),
            _ => None,
        }
    }
}

/// 解析客户端声明的可接受编码集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AcceptedArtifactEncodings {
    pub zstd_patch: bool,
    pub zstd: bool,
}

impl AcceptedArtifactEncodings {
    pub fn parse(raw: &str) -> Self {
        let mut out = Self::default();
        for token in raw.split(',') {
            match token.trim().to_ascii_lowercase().as_str() {
                "zstd-patch" => out.zstd_patch = true,
                "zstd" => out.zstd = true,
                _ => {}
            }
        }
        out
    }

    pub fn wants_any_encoding(self) -> bool {
        self.zstd_patch || self.zstd
    }
}

/// 校验字符串是否为合法的 64 位小写 hex SHA-256。
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 判定产物文件名是否属于已压缩格式（对其再做 zstd 压缩收益极低，直接走 `identity`）。
pub fn is_already_compressed_artifact(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".zip", ".gz", ".zst", ".apk", ".ipa", ".tgz", ".xz", ".tzst"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// 判定产物文件名是否为 `zstd-patch` 差量候选（仅未压缩 `.tar`，天然排除 `.tar.gz`/`.tar.zst`）。
pub fn is_zstd_delta_candidate(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".tar")
}

/// 计算 `ceil(log2(n))`；`n <= 1` 返回 0。
pub const fn ceil_log2(n: u64) -> u8 {
    if n <= 1 {
        return 0;
    }
    (64 - (n - 1).leading_zeros()) as u8
}

/// 计算 `zstd-patch` 的动态 `WindowLog`：`ceil_log2(span).clamp(20, 31)`。
///
/// 传入基线体积 `base_size`（及可选的新旧跨度），确保当 `base_size` 恰好为 2 的幂且新文件头部
/// 插入少量偏移（例如 +17 KiB）时，窗口仍覆盖整个基线与新偏移而不丢匹配。
pub fn compute_patch_window_log(base_size: u64, new_size: u64) -> u8 {
    // 真实跨度在头插错位场景下约为 base_size + delta；取 base_size 与 new_size 的较大值
    // 并叠加少量偏移余量（1/16，上限至 WindowLog=31），保证 1.8 GiB 内安全落入 2 GiB 窗口。
    let effective = base_size
        .max(new_size)
        .saturating_add(base_size / 16)
        .max(base_size);
    ceil_log2(effective).clamp(MIN_PATCH_WINDOW_LOG, MAX_PATCH_WINDOW_LOG)
}

/// 根据基线大小选择 `zstd-patch` 压缩档位：`<= 800 MiB` 用 level 6，`> 800 MiB` 用 level 3。
pub const fn select_patch_compression_level(base_size: u64) -> i32 {
    if base_size <= PATCH_LEVEL_THRESHOLD_BYTES {
        6
    } else {
        3
    }
}

/// 判断编码后体积是否达到收益门槛（严格小于原文件 95%）。
pub const fn is_encoding_beneficial(encoded_size: u64, raw_size: u64) -> bool {
    if raw_size == 0 {
        return false;
    }
    (encoded_size as u128) * 100 < (raw_size as u128) * (BENEFICIAL_SIZE_PERCENT_THRESHOLD as u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_encodings_parses_comma_separated_tokens() {
        let both = AcceptedArtifactEncodings::parse("zstd-patch, zstd");
        assert!(both.zstd_patch);
        assert!(both.zstd);
        assert!(both.wants_any_encoding());

        let only_zstd = AcceptedArtifactEncodings::parse("zstd");
        assert!(!only_zstd.zstd_patch);
        assert!(only_zstd.zstd);

        let none = AcceptedArtifactEncodings::parse("identity, gzip");
        assert!(!none.wants_any_encoding());
    }

    #[test]
    fn compressed_and_tar_candidate_classification_is_mutually_consistent() {
        assert!(is_zstd_delta_candidate("acme-app-ios-sim-x86_64.app.tar"));
        assert!(is_zstd_delta_candidate("APP.TAR"));
        assert!(!is_zstd_delta_candidate("acme-app-ios-sim-x86_64.app.tar.gz"));
        assert!(!is_zstd_delta_candidate("acme-app-ios-sim-x86_64.app.tar.zst"));
        assert!(!is_zstd_delta_candidate("app-debug.apk"));

        assert!(!is_already_compressed_artifact("acme-app-ios-sim-x86_64.app.tar"));
        for compressed in [
            "app.zip",
            "app.tar.gz",
            "app.tar.zst",
            "app.apk",
            "app.ipa",
            "app.tgz",
            "app.tar.xz",
            "app.tzst",
        ] {
            assert!(
                is_already_compressed_artifact(compressed),
                "{compressed} 必须识别为已压缩格式"
            );
        }
    }

    #[test]
    fn ceil_log2_and_window_log_respect_bounds_and_level_threshold() {
        assert_eq!(ceil_log2(0), 0);
        assert_eq!(ceil_log2(1), 0);
        assert_eq!(ceil_log2(2), 1);
        assert_eq!(ceil_log2(1024 * 1024), 20);
        assert_eq!(ceil_log2(1024 * 1024 + 1), 21);

        // 小基线 clamp 到 20
        assert_eq!(compute_patch_window_log(512 * 1024, 512 * 1024), 20);
        // 精确 2 MiB 基线 + 17 KiB 错位，窗口须升至 22 以覆盖整份前缀+错位
        assert_eq!(
            compute_patch_window_log(2 * 1024 * 1024, 2 * 1024 * 1024 + 17 * 1024),
            22
        );
        // 1.8 GiB 基线安全落在 31
        assert_eq!(
            compute_patch_window_log(MAX_PATCH_BASE_BYTES, MAX_PATCH_BASE_BYTES),
            31
        );

        assert_eq!(select_patch_compression_level(800 * 1024 * 1024), 6);
        assert_eq!(select_patch_compression_level(800 * 1024 * 1024 + 1), 3);

        #[cfg(target_pointer_width = "64")]
        assert_eq!(max_supported_window_log(), 31);
        #[cfg(not(target_pointer_width = "64"))]
        assert!(max_supported_window_log() <= 30);
    }

    #[test]
    fn beneficial_threshold_requires_strictly_less_than_95_percent() {
        assert!(!is_encoding_beneficial(0, 0));
        assert!(is_encoding_beneficial(94, 100));
        assert!(!is_encoding_beneficial(95, 100));
        assert!(!is_encoding_beneficial(100, 100));
    }

    #[test]
    fn sha256_hex_validation_accepts_only_64_lowercase_hex() {
        assert!(is_valid_sha256_hex(&"a".repeat(64)));
        assert!(is_valid_sha256_hex(&"0123456789abcdef".repeat(4)));
        assert!(!is_valid_sha256_hex(&"A".repeat(64)));
        assert!(!is_valid_sha256_hex(&"a".repeat(63)));
        assert!(!is_valid_sha256_hex("../etc/passwd"));
    }
}
