//! 机器输出写器——一行一个 JSON（NDJSON 的单行形态；capabilities 是单对象一行）。
//!
//! **stdout 纯净性**（05-CLI与IDE协议.md §四）的核心落点：machine 模式下 stdout 只允许出现
//! 协议 JSON 行。这里的 `write_json_line` 是唯一向 stdout 写机器输出的入口，配合
//! `cli/output.rs::Emitter` 把人类可读输出全部让出 stdout（human 模式才走 stdout；
//! machine 模式人类诊断走 stderr）。
//!
//! 写器对 `&mut impl Write` 泛型，测试可注入 `Vec<u8>` 断言字节级输出，不碰真实 stdout。

use std::io::{self, Write};

use crate::ide::events::IdeEvent;
use crate::ide::capability::CapabilityHandshake;

/// 把一个协议值写成一行 JSON 并 flush（NDJSON 要求每行立即落盘，插件逐行消费）。
pub fn write_json_line<W: Write>(w: &mut W, value: &impl serde::Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *w, value)?;
    w.write_all(b"\n")?;
    w.flush()
}

/// 写一个 IDE 事件（一行 JSON）。
pub fn write_event<W: Write>(w: &mut W, event: &IdeEvent) -> io::Result<()> {
    write_json_line(w, event)
}

/// 写 capability 握手（一行 JSON——单对象既是 json 也是 ndjson 的一个元素）。
pub fn write_handshake<W: Write>(w: &mut W, hs: &CapabilityHandshake) -> io::Result<()> {
    write_json_line(w, hs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::events::{
        CompletedEvent, IdeEvent, TerminalJobStatus,
    };

    #[test]
    fn write_event_emits_one_compact_json_line_with_newline() {
        let mut buf = Vec::new();
        write_event(
            &mut buf,
            &IdeEvent::Completed(CompletedEvent {
                job_id: Some("job_x".into()),
                job_status: TerminalJobStatus::Succeeded,
                exit_code: 0,
                duration_ms: 42,
            }),
        )
        .unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(
            text,
            "{\"event\":\"completed\",\"jobId\":\"job_x\",\"jobStatus\":\"succeeded\",\"exitCode\":0,\"durationMs\":42}\n",
            "每行一个紧凑 JSON，行尾一个换行"
        );
    }
}
