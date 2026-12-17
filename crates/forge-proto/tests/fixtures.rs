//! forge-proto 契约测试：fixtures/protocol/manifest.json 里的每条 fixture 按声明的 schema
//! 反序列化（+ 语义校验，见 src/semantics.rs），断言结果与 `valid` 字段一致
//! （docs/testing/01-协议契约测试.md §5）。与 manager 侧 schema/__tests__/fixtures.test.ts
//! 跑同一份 fixture 清单——两端对同一份协议只应有一种解释。

mod common;

use common::{check_schema, load_fixture_value, load_manifest};

#[test]
fn manifest_非空() {
    let fixtures = load_manifest();
    assert!(!fixtures.is_empty(), "fixtures/protocol/manifest.json 是空的");
}

#[test]
fn 每条_fixture_的_valid_valid_与声明一致() {
    let fixtures = load_manifest();
    let mut failures = Vec::new();

    for f in &fixtures {
        let value = load_fixture_value(f);
        let result = check_schema(&f.schema, &value);
        let ok = result.is_ok();
        if ok != f.valid {
            failures.push(format!(
                "{} (schema={}, expect valid={}): {}",
                f.id,
                f.schema,
                f.valid,
                result.err().unwrap_or_else(|| "<解析成功，但期望失败>".to_string())
            ));
        }
    }

    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
