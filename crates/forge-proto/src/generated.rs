//! 由 build.rs 现场生成，每个 schema/*.json 对应一个子模块（模块名 = schema 名的 snake_case）。
#![allow(clippy::all)]

include!(concat!(env!("OUT_DIR"), "/mod.rs"));

/// 与 build.rs 同源生成的 schema 名清单（PascalCase，如 manager schema registry 里的 key）。
pub mod schema_names {
    include!(concat!(env!("OUT_DIR"), "/schema_names.rs"));
}
