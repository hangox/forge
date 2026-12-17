//! `forge capabilities --output json` —— capability 握手（05-CLI与IDE协议.md §三）。
//!
//! 这是插件启动时问 CLI「你是谁、能做什么」的唯一入口。输出是**单对象一行 JSON**（json 与
//! ndjson 在此等价：一个对象就是一行）。`clientVersion` 只作展示/诊断，兼容性判定以
//! `ideProtocolVersion` + `features` 为准（见 `ide/capability.rs` 文件头）。

use crate::cli::ExitCode;
use crate::cli::output::OutputFormat;
use crate::ide::capability::{CapabilityHandshake, IDE_PROTOCOL_VERSION, all_features};

pub async fn run(_output: Option<OutputFormat>) -> ExitCode {
    // `--output` 没传也默认按 json 握手输出——这个命令没有 human 形态，握手本身就是机器面。
    let handshake = CapabilityHandshake {
        client_version: env!("FORGE_VERSION").to_string(),
        ide_protocol_version: IDE_PROTOCOL_VERSION,
        features: all_features(),
    };

    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match crate::ide::emit::write_handshake(&mut lock, &handshake) {
        Ok(()) => ExitCode::Success,
        Err(err) => {
            // stdout 写坏了没有退路——按基础设施失败报，stderr 说明原因。
            eprintln!("✕ 输出 capability 握手失败: {err:#}");
            ExitCode::Infra
        }
    }
}
