//! 求助方本机的审计日志（docs/design/36 §11）。
//!
//! # 记什么、不记什么
//!
//! 记：会话创建 / 绑定 / 陌生人尝试 / **每条命令的开始与结束**（含 stdout 与 stderr 的
//! **内容**、退出码、耗时、超时与截断标志）/ 会话结束原因。
//! 不记：密钥、joinerToken、verifier（那三样在整个 `debug_session` 里都只活在内存里）。
//!
//! **为什么输出内容要进日志**：远程求助的验收场景之一是"求助方说没收到结果"。那时要能
//! 回答的是"这条命令**到底**产出了什么"，而不是"我们转发过 N 字节"——后者在转发链路出
//! 问题时正好也是同一个数字。所以日志里存的是**内容**。
//!
//! # 落点与权限
//!
//! `~/.forge/debug-sessions/<yyyyMMdd-HHmmss>-<sid>.jsonl`，目录 `0700`、文件 `0600`
//! （§11）。每次会话一个新文件，不做轮转/清理——**这是已知缺口**：日志会一直堆着。
//! 不在这里顺手加"保留 7 天"的清理，是因为 §11 没规定保留期，而一个没人决定过的保留期
//! 一旦写进代码，删日志这件事就变成了隐式的、没人复核过的行为。
//!
//! # 一个诚实的折衷：内容按 UTF-8 有损转换
//!
//! 命令输出可能是任意字节（§8 的 `Stdout`/`Stderr` 帧就明说不做 UTF-8 校验）。而 jsonl
//! 是文本格式，装不下非法 UTF-8。这里用 `from_utf8_lossy`，非法字节变成 `�`。
//! ⚠️ **这只影响日志文件，不影响线上转发**（那条路径是裸字节，逐字节不变）。
//! 反过来做（base64）能无损，但日志就不可读了——而这份日志的**唯一**用途是人去看它。
//! 这个取舍写在这里，免得下一个人以为它是疏忽。

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::config::global::forge_home;

/// 一次会话的审计日志写入器。
pub struct AuditLog {
    path: PathBuf,
    file: std::fs::File,
    /// 已经提示过一次写入失败（避免每条命令都刷屏，把真正的错误淹掉）。
    warned: bool,
}

/// 一条审计记录。**字段名进 jsonl，改它们等于改格式**（验收与排障会照它们取字段）。
///
/// ⚠️ **`rename_all_fields` 不是可省的**：枚举级的 `rename_all` 只改**变体名**（`CommandFinished`
/// → tag `commandFinished`），**字段名一个都不动**。少了它，行里出现的是 `conn_id`/`exit_code`，
/// 而测试与验收脚本按 `connId`/`exitCode` 取——取不到时是 `undefined`，不报错（§厽那一族）。
/// 顺带一个含义：**全仓的 JSON 字段名一律 camelCase**（manager 侧是 TS，这条与它对齐）。
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum AuditRecord {
    /// 会话创建。`codeExpiresAt` 是配对码的过期时刻（10 分钟），不是会话时长。
    SessionCreated {
        sid: String,
        ttl_seconds: u64,
        project_dir: String,
        code_expires_at_ms: i64,
    },
    /// 协助方首次绑定成功（计时从这一刻开始，§六）。
    PeerBound { joiner_ip: Option<String> },
    /// 有人拿着码在试，但不是第一个使用者（§7.2）。**这条是"码可能外泄了"的唯一现场**，
    /// 界面上也要插一条警告。
    ForeignJoinAttempt { ip: Option<String> },
    /// 一条命令开始执行。
    CommandStarted {
        conn_id: String,
        command: String,
        cwd: String,
    },
    /// 一条命令结束。`stdout`/`stderr` 是**内容**（受 §9.1 的上限约束），不是长度。
    CommandFinished {
        conn_id: String,
        exit_code: i32,
        signal: Option<i32>,
        timed_out: bool,
        truncated: bool,
        cancelled: bool,
        duration_ms: u64,
        stdout: String,
        stderr: String,
    },
    /// 协议层出了不该出的事（解密失败、计数器跳号、重复 connId、看不懂的控制帧……）。
    ///
    /// **单独一条记录，而不是塞进 `SessionEnded` 的 reason 里**：reason 只有七个取值（§六），
    /// 而这里要回答的是"到底是什么不对"——事后查日志的人需要知道是**哪条连接**、**哪一帧**，
    /// 那两样在 `SessionEnded{reason:"protocol_error"}` 里一个字都留不下。
    ProtocolViolation { conn_id: Option<String>, detail: String },
    /// 会话结束（§六的七种原因之一，原样记下）。
    SessionEnded { reason: String },
}

impl AuditLog {
    /// 为一次会话新建日志文件。目录不存在则创建（`0700`）。
    pub fn create(sid: &str, started_at: std::time::SystemTime) -> Result<Self> {
        let dir = sessions_dir()?;
        create_dir_private(&dir)?;
        let path = dir.join(format!("{}-{sid}.jsonl", timestamp(started_at)));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("创建审计日志 {} 失败", path.display()))?;
        set_file_private(&path)?;
        Ok(Self { path, file, warned: false })
    }

    /// 日志文件路径（展示给用户看的那个，界面与 CLI 都会打印它）。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加一条记录。
    ///
    /// ⚠️ **写失败不向上传播**：审计是"尽力而为"的旁路，让它把一条正在跑的命令搞失败
    /// 是本末倒置。但**也不能完全静默**——盘满/权限变了会一直失败，而那时用户以为日志在记。
    /// ⇒ 打一行 warning 到 stderr，且**只在第一次失败时打**（每次命令都打会让日志淹掉真正
    /// 的错误）。
    pub fn append(&mut self, record: &AuditRecord) {
        match serde_json::to_string(record) {
            Ok(line) => {
                if let Err(err) = writeln!(self.file, "{line}") {
                    self.warn_once(&err);
                }
            }
            Err(err) => self.warn_once(&err),
        }
    }

    fn warn_once(&mut self, err: &dyn std::fmt::Display) {
        if self.warned {
            return;
        }
        self.warned = true;
        eprintln!(
            "⚠️ 审计日志写入失败（后续失败不再重复提示）：{} —— {err}",
            self.path.display()
        );
    }
}

/// 会话日志目录：`~/.forge/debug-sessions/`。
pub fn sessions_dir() -> Result<PathBuf> {
    Ok(forge_home()?.join("debug-sessions"))
}

/// `yyyyMMdd-HHmmss`（本地时间）。
fn timestamp(at: std::time::SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = at.into();
    dt.format("%Y%m%d-%H%M%S").to_string()
}

#[cfg(unix)]
fn create_dir_private(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.exists() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("创建 {} 失败", dir.display()))
}

#[cfg(not(unix))]
fn create_dir_private(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("创建 {} 失败", dir.display()))
}

#[cfg(unix)]
fn set_file_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设置 {} 权限失败", path.display()))
}

#[cfg(not(unix))]
fn set_file_private(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 记录是合法的_jsonl_且字段名是驼峰() {
        let record = AuditRecord::CommandFinished {
            conn_id: "ab".repeat(16),
            exit_code: 0,
            signal: None,
            timed_out: false,
            truncated: false,
            cancelled: false,
            duration_ms: 12,
            stdout: "ok\n".to_owned(),
            stderr: String::new(),
        };
        let line = serde_json::to_string(&record).expect("序列化失败");
        let value: serde_json::Value = serde_json::from_str(&line).expect("不是合法 JSON");
        assert_eq!(value["event"], "commandFinished");
        // 字段名进协议（验收脚本与界面会按名取），所以逐个钉住
        for key in [
            "connId",
            "exitCode",
            "signal",
            "timedOut",
            "truncated",
            "cancelled",
            "durationMs",
            "stdout",
            "stderr",
        ] {
            assert!(value.get(key).is_some(), "缺字段 {key}：{line}");
        }
        // 行内不能有裸换行（jsonl 的"一行一条"会被破坏）
        assert!(!line.contains('\n'));
    }

    #[test]
    fn 输出里的换行被转义而不是撑破一行() {
        let record = AuditRecord::CommandFinished {
            conn_id: "cd".repeat(16),
            exit_code: 0,
            signal: None,
            timed_out: false,
            truncated: false,
            cancelled: false,
            duration_ms: 1,
            stdout: "line1\nline2\n".to_owned(),
            stderr: String::new(),
        };
        let line = serde_json::to_string(&record).unwrap();
        assert_eq!(line.matches('\n').count(), 0, "换行必须被转义，否则 jsonl 一行一条的约定破掉");
        let back: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(back["stdout"], "line1\nline2\n", "还原后内容必须逐字节一样");
    }

    #[test]
    fn 时间戳格式是_yyyy_mmdd_hh_mm_ss() {
        // 固定一个时刻，只验格式（不验时区——时区由 `chrono::Local` 决定，机器相关）
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_760_000_000);
        let s = timestamp(t);
        assert_eq!(s.len(), 15, "yyyyMMdd-HHmmss 固定 15 个字符，实际 {s:?}");
        assert_eq!(s.as_bytes()[8], b'-');
        assert!(s.chars().enumerate().all(|(i, c)| if i == 8 { c == '-' } else { c.is_ascii_digit() }));
    }
}
