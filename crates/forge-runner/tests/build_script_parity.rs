//! `crates/forge-runner/build.rs` 与 `crates/forge-client/build.rs` 必须保持同步。
//!
//! 【为什么有两份】版本号注入逻辑（`CI_COMMIT_TAG` → `git describe` → `<pkg>-unknown`）
//! client 和 runner 各需要一份。**故意没有抽成共享 crate**：为 62 行去重引入一个
//! build-dependency crate 不划算（build script 的依赖会拖慢每个 clean build）。
//!
//! 🔴 **但"两份副本"有一个静默失效模式：改了一份忘了另一份，而没有任何东西会报错。**
//! 两边各自都能编译、各自的测试都能过，只是有一天 client 的版本号策略变了、runner 的没变
//! ——而这件事只有在有人**同时**查两个二进制的版本时才会暴露。
//!
//! ⇒ 这条测试就是把那个静默失效变成一个会响的东西：**逐字节比对两份文件的正文**
//! （跳过各自的模块头注释，那部分本来就该不同：一个说 forge-runner、一个说 forge-client）。
//!
//! 【判据自查】"有没有一个更笨的实现也能通过这条测试？"——有一个：如果两份文件**都**被删空，
//! 比较也会通过。所以下面额外断言了正文非空、且包含那三个取值来源的关键标识
//! （`CI_COMMIT_TAG` / `describe` / `unknown`）——只比"相等"是不够的。

use std::path::PathBuf;

fn crates_dir() -> PathBuf {
    // CARGO_MANIFEST_DIR = crates/forge-runner
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("crates/ 目录").to_path_buf()
}

/// 取正文：跳过开头连续的 `//!` 模块头注释（两份的模块头本来就不同）。
fn body(text: &str) -> String {
    text.lines()
        .skip_while(|l| l.trim_start().starts_with("//!") || l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

#[test]
fn runner_and_client_build_scripts_stay_in_sync() {
    let runner_path = crates_dir().join("forge-runner/build.rs");
    let client_path = crates_dir().join("forge-client/build.rs");
    let runner = std::fs::read_to_string(&runner_path).expect("读 forge-runner/build.rs 失败");
    let client = std::fs::read_to_string(&client_path).expect("读 forge-client/build.rs 失败");

    let (rb, cb) = (body(&runner), body(&client));

    // 先证明比较对象是有内容的——"两份都空"同样能让相等成立（§㊸ 的那个更笨的实现）。
    assert!(
        rb.len() > 200 && cb.len() > 200,
        "两份 build.rs 的正文都应当有实质内容（runner {} 字节 / client {} 字节）——\
         如果比较的是两份空内容，下面那条相等断言会通过但什么都没保证",
        rb.len(),
        cb.len()
    );
    for needle in ["CI_COMMIT_TAG", "describe", "unknown", "FORGE_VERSION"] {
        assert!(rb.contains(needle), "forge-runner/build.rs 正文里应当有 {needle}（三级取值来源之一）");
    }

    assert_eq!(
        rb, cb,
        "两份 build.rs 的正文已经分叉。它们是有意的两份副本（不抽共享 crate），\
         但**不一致时不会有任何东西报错**——改一份就必须同步另一份。\n\
         runner: {}\nclient: {}",
        runner_path.display(),
        client_path.display()
    );
}
