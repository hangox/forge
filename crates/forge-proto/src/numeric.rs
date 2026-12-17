//! 数值范围约束的集中校验（review 发现的系统性缺口，见 semantics.rs 顶部的说明）。
//!
//! typify 对 JSON Schema 里纯数字类型的 `minimum`/`maximum` **完全不生成运行时校验**——
//! 只有字符串 `pattern` 会被编译成带 `TryFrom<String>` 的 newtype，数字约束一律退化成裸
//! `i64`/`f64`，`minimum`/`maximum` 只留在文档注释里（用 `cargo build -p forge-proto` 生成物
//! 里的任意一个数字字段搜 "minimum" 就能验证这一点）。
//!
//! 这不是能靠"哪个字段漏了就补哪个字段"解决的问题——新增一个带数值约束的字段时，
//! 理想情况是复用这里已有的一个校验函数，而不是在某个 `impl ValidateSemantics` 里
//! 现写一段 `if x < 0.0 || x > 100.0`。所以按**约束的种类**（而不是按字段）集中定义，
//! 每种约束只有一处"什么范围合法"的定义，被多个 `impl ValidateSemantics` 复用。
//!
//! zod 侧的对应真相源：manager/schema/common.ts 的 `percentage`/`ratio`/`posixMode`，
//! 以及 errors.ts 里 `errorFixture.httpStatus` 的 `.min(400).max(599)`。

/// 0~100（含端点）。对应 zod `percentage`。字段例：Runner/RunnerHealthz/HeartbeatRequest/
/// DebugRunnerResponse 的 `diskFreePct`。
pub fn validate_percentage(value: f64, field: &str) -> Result<(), String> {
    if !(0.0..=100.0).contains(&value) {
        return Err(format!("{field}={value} 超出 0..=100（percentage）"));
    }
    Ok(())
}

/// 0~1（含端点）。对应 zod `ratio`。字段例：DashboardResponse.metrics 的
/// `queueWaitRatio7d`/`runnerSwitchRatio7d`/`successRate7d`。与 percentage 量纲不同，不要混用。
pub fn validate_ratio(value: f64, field: &str) -> Result<(), String> {
    if !(0.0..=1.0).contains(&value) {
        return Err(format!("{field}={value} 超出 0..=1（ratio）"));
    }
    Ok(())
}

/// 400~599（含端点）。对应 errors.ts `errorFixture.httpStatus`。
pub fn validate_http_status(value: i64, field: &str) -> Result<(), String> {
    if !(400..=599).contains(&value) {
        return Err(format!(
            "{field}={value} 不是合法的 HTTP 错误状态码（400..=599）"
        ));
    }
    Ok(())
}

/// POSIX mode 只允许低 9 位（0~0o777），拒绝 setuid/setgid/sticky（0o7000 区间）。
/// 对应 zod `posixMode`。字段例：ManifestEntry.mode、ChangesetMeta.upserts[].mode
/// ——两者共用同一个 zod `posixMode` 类型（entities.ts: `changesetUpsert = manifestEntry.extend(...)`），
/// Rust 侧同样复用这一个函数，而不是各写一份。
pub fn validate_posix_mode(value: i64, field: &str) -> Result<(), String> {
    if !(0..=0o777).contains(&value) {
        return Err(format!(
            "{field}={value:#o} 超出 0o777 或含 setuid/setgid/sticky 位（0o7000）"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentage_边界() {
        assert!(validate_percentage(0.0, "x").is_ok());
        assert!(validate_percentage(100.0, "x").is_ok());
        assert!(validate_percentage(-0.1, "x").is_err());
        assert!(validate_percentage(100.1, "x").is_err());
    }

    #[test]
    fn ratio_边界() {
        assert!(validate_ratio(0.0, "x").is_ok());
        assert!(validate_ratio(1.0, "x").is_ok());
        assert!(validate_ratio(1.01, "x").is_err());
    }

    #[test]
    fn http_status_边界() {
        assert!(validate_http_status(400, "x").is_ok());
        assert!(validate_http_status(599, "x").is_ok());
        assert!(validate_http_status(399, "x").is_err());
        assert!(validate_http_status(600, "x").is_err());
        assert!(validate_http_status(200, "x").is_err()); // 200 不是错误状态码
    }

    #[test]
    fn posix_mode_边界() {
        assert!(validate_posix_mode(0o755, "x").is_ok());
        assert!(validate_posix_mode(0o777, "x").is_ok());
        assert!(validate_posix_mode(0o4755, "x").is_err()); // setuid
        assert!(validate_posix_mode(-1, "x").is_err());
    }
}
