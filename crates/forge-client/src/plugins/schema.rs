//! 轻量级 JSON Schema 校验器（docs/design/48 §4.2）。
//!
//! 零第三方依赖，覆盖插件 `optionsSchema` 所需核心关键字：
//! `type`（单类型或类型数组）、`required`、`properties`、`additionalProperties`（bool 或子 Schema）、
//! `enum`、`items`。用于 `forge run --task --dry-run`、`forge plugin doctor` 与运行前离线强校验，
//! 彻底补齐 `#[serde(flatten)] options` 的静默拼错盲区。

use std::collections::BTreeMap;

use serde_json::Value;

/// 使用插件声明的 `optionsSchema` 校验配置 `options` 对象。
/// 返回所有违例路径与原因列表；空列表表示校验通过。
pub fn validate_options_against_schema(
    options: &BTreeMap<String, Value>,
    schema: &Value,
) -> Vec<String> {
    let mut map = serde_json::Map::with_capacity(options.len());
    for (k, v) in options {
        map.insert(k.clone(), v.clone());
    }
    let root_value = Value::Object(map);
    let mut errors = Vec::new();
    validate_value(&root_value, schema, "options", &mut errors);
    errors
}

/// 递归校验任意 JSON 值是否符合轻量 Schema 子集。
pub fn validate_value(value: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) {
    if let Some(flag) = schema.as_bool() {
        if !flag {
            errors.push(format!("{path}: 不允许配置该字段（schema = false）"));
        }
        return;
    }
    let Some(schema_obj) = schema.as_object() else {
        return;
    };

    // 1. type 校验（支持字符串或字符串数组）
    if let Some(type_decl) = schema_obj.get("type") {
        let mut allowed = Vec::new();
        match type_decl {
            Value::String(s) => allowed.push(s.as_str()),
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        allowed.push(s);
                    }
                }
            }
            _ => {}
        }
        if !allowed.is_empty() && !allowed.iter().any(|ty| matches_json_type(value, ty)) {
            errors.push(format!(
                "{path}: 类型不匹配，期望 {}，实际为 {}",
                allowed.join(" | "),
                json_type_name(value)
            ));
            // 类型不符时不再继续校验 object/array 子属性，避免噪声级联
            return;
        }
    }

    // 2. enum 校验
    if let Some(Value::Array(allowed_values)) = schema_obj.get("enum")
        && !allowed_values.iter().any(|candidate| candidate == value)
    {
        let formatted: Vec<String> = allowed_values.iter().map(|v| v.to_string()).collect();
        errors.push(format!(
            "{path}: 取值 {} 不在允许枚举集合 [{}] 内",
            value,
            formatted.join(", ")
        ));
    }

    // 3. object 规则：required / properties / additionalProperties
    if let Value::Object(obj) = value {
        if let Some(Value::Array(req_keys)) = schema_obj.get("required") {
            for key_val in req_keys {
                if let Some(key) = key_val.as_str()
                    && !obj.contains_key(key)
                {
                    errors.push(format!("{path}.{key}: 缺少必填项 `{key}`"));
                }
            }
        }

        let props = schema_obj.get("properties").and_then(|v| v.as_object());
        let additional = schema_obj.get("additionalProperties");

        for (k, v) in obj {
            let child_path = format!("{path}.{k}");
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                validate_value(v, prop_schema, &child_path, errors);
            } else if let Some(add_schema) = additional {
                match add_schema {
                    Value::Bool(false) => {
                        let known: Vec<&str> = props
                            .map(|p| p.keys().map(String::as_str).collect())
                            .unwrap_or_default();
                        if known.is_empty() {
                            errors.push(format!("{child_path}: 不允许的未知配置键 `{k}`"));
                        } else {
                            errors.push(format!(
                                "{child_path}: 不允许的未知配置键 `{k}`（合法键: {}）",
                                known.join(", ")
                            ));
                        }
                    }
                    Value::Bool(true) => {}
                    sub_schema => validate_value(v, sub_schema, &child_path, errors),
                }
            }
        }
    }

    // 4. array 规则：items
    if let Value::Array(items) = value
        && let Some(item_schema) = schema_obj.get("items")
    {
        for (idx, item) in items.iter().enumerate() {
            validate_value(item, item_schema, &format!("{path}[{idx}]"), errors);
        }
    }
}

fn matches_json_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        _ => true,
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_required_types_enum_items_and_additional_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["bundleId", "mode"],
            "properties": {
                "bundleId": { "type": "string" },
                "mode": { "type": "string", "enum": ["dev", "release"] },
                "retries": { "type": "integer" },
                "flags": { "type": "array", "items": { "type": "string" } },
                "nullableNote": { "type": ["string", "null"] }
            }
        });

        let mut ok_opts = BTreeMap::new();
        ok_opts.insert("bundleId".into(), serde_json::json!("com.example.app"));
        ok_opts.insert("mode".into(), serde_json::json!("dev"));
        ok_opts.insert("retries".into(), serde_json::json!(3));
        ok_opts.insert("flags".into(), serde_json::json!(["a", "b"]));
        ok_opts.insert("nullableNote".into(), Value::Null);
        assert!(validate_options_against_schema(&ok_opts, &schema).is_empty());

        let mut bad_opts = BTreeMap::new();
        bad_opts.insert("bundlId".into(), serde_json::json!("typo"));
        bad_opts.insert("mode".into(), serde_json::json!("staging"));
        bad_opts.insert("retries".into(), serde_json::json!(1.5));
        bad_opts.insert("flags".into(), serde_json::json!(["ok", 42]));
        let errs = validate_options_against_schema(&bad_opts, &schema);
        assert!(errs.iter().any(|e| e.contains("缺少必填项 `bundleId`")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("未知配置键 `bundlId`")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("不在允许枚举集合")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("options.retries")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("options.flags[1]")), "{errs:?}");
    }
}
