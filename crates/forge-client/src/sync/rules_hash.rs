//! `syncRulesHash`：跨端必须字节级一致的算法（docs/client/03「syncRulesHash 的精确算法」）。
//! 这里是那份规格的 client 侧落地，**逐字对照 runner 侧的权威参考实现**
//! （`crates/forge-runner/src/api/sync.rs::compute_rules_hash`）——两边不一致不会报错，
//! 只会让每次同步都误判"规则变了"从而退化成全量重建（唯一会立刻暴露的时刻是
//! `workspace-init`：runner 用 `exclude` 自己重算一遍跟请求体比对，不一致直接
//! `400 SYNC_RULES_HASH_MISMATCH`）。改这个函数前先改文档，不要让两边分叉。
//!
//! **排序必须是 UTF-8 字节序，不是任何语言的"默认字符串排序"**——JS/Java 默认按
//! UTF-16 码元比较，在补充平面字符（emoji、部分 CJK 扩展字符）上跟 UTF-8 字节序会排出
//! 相反的顺序。Rust 的 `Vec<String>::sort()`（`Ord for String`）逐字节比较底层 UTF-8
//! 编码，天然就是要求的排序方式，这里不需要额外实现什么——但这一点是文档特意为
//! "非 Rust 实现方"写的，Rust 侧只是恰好符合，不是这条规则天然只对 Rust 成立。

use sha2::{Digest, Sha256};

/// `exclude`：`syncRules.exclude` 原始数组，未排序、可能含重复项——这里不做任何清洗
/// （不去重、不做大小写规整），"两个数组内容不同，hash 就该不同"是唯一要保证的性质。
pub fn compute_rules_hash(exclude: &[String]) -> String {
    let mut sorted = exclude.to_vec();
    sorted.sort();
    let canonical = serde_json::json!({ "exclude": sorted });
    let bytes = serde_json::to_vec(&canonical).expect("序列化 exclude 规则失败");
    let digest = Sha256::digest(&bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 三条期望值**不是**用这个函数自己反推出来的（那样测试永远通不过"实现本身错了"这
    /// 一类 bug）——是独立用 `shasum -a 256` 对文档规格描述的规范化 JSON 字符串手算出来的：
    /// `printf '%s' '{"exclude":["**/build/",".git/"]}' | shasum -a 256`，其余两条同理。
    /// 这是这个算法"必须跨语言字节级一致"的性质决定的：只对着自己的实现自测，测不出
    /// "两边分叉"这一类真正会发生的错误。
    #[test]
    fn matches_independently_computed_reference_hash() {
        let hash = compute_rules_hash(&[".git/".to_string(), "**/build/".to_string()]);
        assert_eq!(hash, "sha256:0c1986b9db656da3bae8fd3d523567eae422e2375dbe8b10c0073206b32cdb47");
    }

    #[test]
    fn empty_exclude_array_hashes_normally_not_a_special_cased_constant() {
        let hash = compute_rules_hash(&[]);
        assert_eq!(hash, "sha256:cf4773a812c28cad122bf9bee095f701ae22bc4913a36c4ea3368cd149e00bfc");
    }

    /// 边界情况表：重复项不去重、大小写不规整，原样参与排序和 hash——大写字母码点小于
    /// 小写字母，`"A/"` 应该排在 `"a/"` 前面。
    #[test]
    fn duplicates_and_case_are_preserved_verbatim_not_normalized() {
        let hash = compute_rules_hash(&["a/".to_string(), "A/".to_string(), "a/".to_string()]);
        assert_eq!(hash, "sha256:4af0bbb9b783ec440fd83afb645423b61be75202ba23c39181e5267cba0c99aa");
    }

    #[test]
    fn input_order_does_not_affect_the_result() {
        let a = compute_rules_hash(&[".git/".to_string(), "**/build/".to_string(), ".kotlin/".to_string()]);
        let b = compute_rules_hash(&["**/build/".to_string(), ".kotlin/".to_string(), ".git/".to_string()]);
        assert_eq!(a, b, "hash 只应该依赖排序后的集合内容，不应该依赖调用方传入数组时的顺序");
    }

    #[test]
    fn different_exclude_sets_produce_different_hashes() {
        let a = compute_rules_hash(&[".git/".to_string()]);
        let b = compute_rules_hash(&[".git/".to_string(), "**/build/".to_string()]);
        assert_ne!(a, b);
    }

    #[test]
    fn hash_has_the_documented_shape() {
        let hash = compute_rules_hash(&[".git/".to_string()]);
        assert!(hash.starts_with("sha256:"), "必须带 sha256: 前缀");
        assert_eq!(hash.len(), "sha256:".len() + 64, "十六进制摘要必须是 64 个字符（32 字节 sha256）");
        assert!(hash["sha256:".len()..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "必须是小写十六进制");
    }
}
