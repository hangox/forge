//! runner-state.json —— 本地持久化的身份 + epoch。
//!
//! docs/runner/03-任务执行.md「重启恢复：epoch 与三步顺序（B5）」：runner 每次进程启动生成新
//! epoch，随后按「补 pending result → 清孤儿容器 → 发新 epoch 心跳」三步恢复，且必须在第一次
//! 心跳之前完成。**T10 范围只做 epoch 本身的生成与持久化**——前两步（pending result 续传、
//! 孤儿容器扫描）显式排除在这批之外（team-lead 原话），main.rs 里留了 TODO 标注位置，不是漏做。

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerState {
    pub runner_id: String,
    pub runner_token: String,
    pub epoch: u64,
    /// D 档 T12：Iroh Endpoint 的检测投影（13-04 §5.2）——不是真相源，是"state 里记录的
    /// endpoint 跟 identity key 是不是同一个"的核对值。`None` = 首次 Iroh 接入（绑定后写）；
    /// 与 key.public 不一致 = 启动拒绝 Iroh（prefer 降 HTTP / required 启动失败），**绝不能
    /// 自动拿新 key 覆盖 Manager 已绑定的 Endpoint**。
    #[serde(default)]
    pub endpoint_id: Option<String>,
}

impl RunnerState {
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("读取 runner-state.json 失败: {}", path.display()))?;
        let state: Self = serde_json::from_str(&raw)
            .with_context(|| format!("解析 runner-state.json 失败: {}", path.display()))?;
        Ok(Some(state))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建 runner-state.json 所在目录失败: {}", parent.display()))?;
        }
        let raw = serde_json::to_string_pretty(self).context("序列化 runner-state.json 失败")?;
        std::fs::write(path, raw).with_context(|| format!("写入 runner-state.json 失败: {}", path.display()))
    }

    /// 生成新 epoch 并立即落盘——必须在第一次心跳之前完成（B5 的 reconciliation barrier 语义
    /// 依赖 manager 能看到"这是一个新 epoch"，任何延迟落盘都会在崩溃时丢失这次递增）。
    pub fn bump_epoch(&mut self, path: &Path) -> Result<()> {
        self.epoch += 1;
        self.save(path)
    }
}
