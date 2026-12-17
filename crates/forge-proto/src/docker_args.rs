//! dockerArgs 的结构性安全校验（docs/design/04-执行环境与镜像.md:68「结构性安全校验」）：
//! runner 只认代码内置的白名单 key，`privileged`/`-v`/`device` 等一律拒绝——这条是硬编码不变量，
//! 不依赖 manager 的 policy 配置（同文件 :61「MAJOR 5 的定案」：runner 不持有 policy 副本，
//! 避免两处真相）。
//!
//! zod 侧真相源：manager/schema/entities.ts 的 `ALLOWED_DOCKER_ARGS_KEYS`，同一个 `dockerArgs`
//! schema 被 `jobConfig`（manager 收件口，进 CreateBuildRequest）与 `jobSpec`（runner 消费口）
//! 两处复用（entities.ts:145 与 :296）。JSON Schema 对 `.refine()` 完全不保留，`dockerArgs`
//! 在生成物里退化成普通 `HashMap<String,String>`——两个消费者都要在 Rust 侧显式校验，
//! 且必须共用同一份白名单常量与同一个校验函数，而不是各写一份（review 发现：最初只在
//! CreateBuildRequest 上做了校验，JobSpec——也就是 runner 真正吃到的那份——完全没有兜底，
//! 违反了"runner 侧结构性安全校验不依赖 manager 是否校验对"的设计前提）。

use std::collections::HashMap;

/// ⚠️ 与 manager/schema/entities.ts 的 ALLOWED_DOCKER_ARGS_KEYS 逐字保持一致。
///
/// 【2026-08-18 收紧】"cpus"/"memory"/"cpuset-cpus" 已从白名单移除，只留 "user"/"network"——
/// 这三个是 runner 的机器属性（docs/runner/03-任务执行.md 的 docker run 映射表），不该由
/// client 声明；manager 侧现在会在协议层直接拒绝（400 INVALID_BODY），不再是"声明了但被
/// 静默忽略"。改这个常量务必同步改 manager/schema/entities.ts 那份，两处不一致这类"两端
/// 一致地错"契约测试抓不出来，只能靠对照文档改对（第五项曾经手滑写成 "cpuset" 少了
/// "-cpus" 后缀，就是这类错误的先例）。
pub const ALLOWED_DOCKER_ARGS_KEYS: &[&str] = &["user", "network"];

pub fn validate_docker_args(docker_args: &HashMap<String, String>) -> Result<(), String> {
    for key in docker_args.keys() {
        if !ALLOWED_DOCKER_ARGS_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "dockerArgs key \"{key}\" 不在白名单 {ALLOWED_DOCKER_ARGS_KEYS:?} 内"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 白名单内的key放行() {
        let mut m = HashMap::new();
        m.insert("user".to_string(), "1000:1000".to_string());
        m.insert("network".to_string(), "host".to_string());
        assert!(validate_docker_args(&m).is_ok());
    }

    #[test]
    fn privileged被拒() {
        let mut m = HashMap::new();
        m.insert("privileged".to_string(), "true".to_string());
        assert!(validate_docker_args(&m).is_err());
    }

    #[test]
    fn 旧的错误值cpuset不再被接受() {
        // 回归：曾经白名单写成 "cpuset"（少了 "-cpus"），docker 实际上没有这个裸 flag，
        // 这条固化"cpuset"本身现在应该被拒绝，防止再手滑改回去。
        let mut m = HashMap::new();
        m.insert("cpuset".to_string(), "0-3".to_string());
        assert!(validate_docker_args(&m).is_err());
    }

    #[test]
    fn cpus_memory_cpuset_cpus已从白名单移除_不再被接受() {
        // 回归（2026-08-18 收紧）：这三个键曾经在白名单里，现在必须被拒绝——它们是 runner
        // 的机器属性，不该由 client 声明（见本文件头注释 + docs/design/04 的同步修订）。
        for key in ["cpus", "memory", "cpuset-cpus"] {
            let mut m = HashMap::new();
            m.insert(key.to_string(), "8".to_string());
            assert!(
                validate_docker_args(&m).is_err(),
                "key {key} 应该被拒绝，实际放行了"
            );
        }
    }
}
