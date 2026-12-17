//! `FORGE_CONTEXT_FILE` 指向的 `context.json`——docs/design/28 §三整节的字段表在这里落成
//! 类型。两侧（client/runner）共用同一个 `schemaVersion=1` 结构，字段语义见原文档，这里
//! 不重复背景，只在容易被凭直觉写错的地方留注释。
//!
//! **接口一致不代表 before 时也凭空有产物**（28 号 §三原话）：`before` 槽的 `artifacts`
//! 恒为空列表、`result_dir`/`job_id`/`execution_id` 该 `None` 就 `None`——构造这个类型的
//! 调用方（执行核，尚未实现）必须按真实槽位诚实填充，这个模块不提供任何"看起来合理"的
//! 默认值去掩盖"这一刻其实还没有这个事实"。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::project::{HookOn, HookPhase, HookSpec};

/// context.json 当前唯一版本。变更字段语义时必须递增，不能就地改变已发布版本的含义
/// （engineer 脚本可能已经按这个版本号分支处理）。
pub const CONTEXT_SCHEMA_VERSION: u32 = 1;

/// `Context::plan_digest`/journal `JournalEntry::plan_digest` 共用的摘要算法——sha256
/// 整个 `HookSpec`（on/phase/script argv/timeout_secs）的规范 JSON 序列化。
///
/// 28 号 §三/§五.2 原话："配置与argv可冻结，脚本及解释器依赖不会自动冻结"——这个摘要只
/// 钉住 **HookSpec 本身的字段**（argv 内容、timeout），钉不住脚本文件的内容或它调用的
/// 解释器版本；那条边界是有意的，不是遗漏。**不哈希整个 TaskConfig**（image/network/
/// cache 等）——那些字段不影响这个钩子实际执行什么命令，混进摘要只会让"配置没变但
/// image 换了"这类无关变化也让 plan_digest 跟着变，削弱它的判别力。
pub fn plan_digest_for(spec: &HookSpec) -> String {
    let json = serde_json::to_vec(spec).expect("HookSpec 的字段都是标准可派生类型，序列化不应失败");
    format!("sha256:{:x}", Sha256::digest(&json))
}

/// 紧邻业务前置阶段的结果。**不是整个远端 job 的终态**——after 的前置只是"业务主步骤
/// 成功"，不伪装成远端已完整终态（28 号 §三："after的前置已成功，不伪装成远端完整job
/// 已终态"）。未知值一律 `None`，不编占位值。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PrecedingResult {
    pub status: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

/// 产物类型——目前只有普通文件与符号链接两种（跟 sync 侧 `LocalEntry`/`Entry` 的分类
/// 一致，但这里不直接复用那两个类型：那两个是同步引擎内部表示，字段集合以后可能各自
/// 独立演进，context.json 是对外契约，不该被内部实现细节的改动连带影响）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactKind {
    File,
    Symlink,
}

/// 本次钩子可见的一个产物条目（`artifacts[]`）。28 号 §三："不能硬编码 `/Users/...` 或
/// 自己拼 `.forge/outputs`"——脚本必须按这里的 `relative_path`/`kind` 选择输入，`path`
/// 只是"当前这台机器上它现在在哪"，不是稳定跨机器标识。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRef {
    pub id: String,
    pub relative_path: String,
    /// 当前执行位置这台机器上的绝对路径——client.after 是本地路径、runner.after 是 runner
    /// 机器上的路径；两者不是同一个文件系统，字段同名只是接口统一，不代表路径可互换。
    pub path: String,
    pub kind: ArtifactKind,
    pub size: u64,
    /// runner.after（候选阶段）可能还没有 hash；client.after（已验证阶段）必须有
    /// （见 [`ArtifactState`]）。
    pub digest: Option<String>,
}

/// 本次产物集合的可信度——三个非 client.before 的槽各自不同（28 号 §三：
/// "before为none，runner.after为candidate，client.after为verified"）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactState {
    /// before 槽恒为此值——它执行时还没有任何产物可谈。
    None,
    /// runner.after：主 script 刚成功，产物是"候选"，哈希可能尚未生成。
    Candidate,
    /// client.after：完整拉取并校验之后，产物已确认。
    Verified,
}

/// 钩子上下文（`context.json`）。构造它的调用方（执行核）必须对每个字段的"这一刻是否
/// 真的有这个事实"负责——本类型不提供默认值，缺字段就是编译错误，不是留一个看起来合理
/// 但实际编造的兜底。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    pub schema_version: u32,
    pub on: HookOn,
    pub phase: HookPhase,
    /// 缺少任务名时为 `None`（28 号 §三："缺少任务名时null"）——不是每次调用都一定来自
    /// 显式 `--task`。
    pub task_name: Option<String>,
    pub invocation_id: String,
    pub attempt_id: String,
    /// 尚未产生或无权威值时为 `None`，绝不编占位 ID（28 号 §三原话）。
    pub job_id: Option<String>,
    pub execution_id: Option<String>,
    /// 当前执行位置的工程根绝对路径——client 是本机路径，runner 是 runner 机器上的路径。
    pub project_root: String,
    pub preceding_result: Option<PrecedingResult>,
    /// 不存在时为空列表，不是 `None`（28 号 §三："不存在时空列表"）。
    pub artifacts: Vec<ArtifactRef>,
    pub artifact_state: ArtifactState,
    /// after 为隔离的可写成果目录（本机绝对路径）；before 恒为 `None`。**这个字段是否为
    /// `None` 只反映 context.json 本身的诚实状态**——"主动清除继承环境里的
    /// `FORGE_RESULT_DIR`" 是注入环境变量那一步（执行核）的职责，不是这个类型的职责。
    pub result_dir: Option<String>,
    /// 有效计划摘要——"不是脚本及全部解释器依赖的内容快照"（28 号 §三原话），是
    /// HookSpec/task 有效配置的摘要，不追踪脚本文件本身内容或解释器版本。
    pub plan_digest: String,
}

impl Context {
    /// 把自己序列化写入 `dir/context.json`，返回写入的路径，供调用方设进
    /// `FORGE_CONTEXT_FILE`。**这个目录该选在哪儿不是这个类型的职责**——raw/work/result
    /// 三层隔离目录的选址属于产物隔离层（28 号 §五.1，尚未接线），这里只管把自己写下去；
    /// 目录不存在时创建（`create_dir_all`，允许调用方传一个还没建过的隔离目录）。
    ///
    /// 用 `std::fs` 而不是 `tokio::fs`：这是执行每个钩子槽只发生一次的小文件写入
    /// （几百字节到几 KB），不是热路径，为它引入 async 文件 I/O 的复杂度不值得——跟
    /// `config/project.rs` 里那几处一次性 git 引导操作用同步 `std::process::Command`
    /// 是同一个判断。
    pub fn write_to_dir(&self, dir: &Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("context.json");
        let json = serde_json::to_vec_pretty(self)
            .expect("Context 的字段全部是标准可派生类型，序列化不应失败");
        std::fs::write(&path, json)?;
        Ok(path)
    }
}

/// 一个钩子步骤的执行结果字段——"日志与StepResult共享on/phase/stepIndex/exitCode/
/// signal/duration/resultDir字段"（28 号 §六原话）。既用于步骤级日志事件，也用于该槽
/// 最终结果的落盘/展示，字段集合两处必须保持同一个类型，不允许分叉成两份形状相似但不同
/// 的结构。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StepResult {
    pub on: HookOn,
    pub phase: HookPhase,
    /// 该槽内从 0 开始的步骤序号——不是全局步骤序号，四槽各自独立计数。
    pub step_index: u32,
    /// 实际退出码；因信号终止、spawn 失败等原因拿不到时为 `None`，不伪造 0/1。
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub duration_ms: u64,
    /// 该槽的结果目录（跟 [`Context::result_dir`] 同一个路径），仅 after 槽有值。
    pub result_dir: Option<String>,
    /// 这一步是不是被槽级 deadline 终止的——跟 `exit_code`/`signal` 正交：子进程收到
    /// TERM/KILL 后完全可能以 `exit_code=Some(0)` 体面退出（比如脚本自己 trap 了信号），
    /// 只看 exit_code 会把"被终止"误判成"成功"（2026-09-08 复核 F2 点名：超时被子进程
    /// exit 0 洗成功）。`true` 时这一步必须被上层当成失败处理，不能只看 exit_code。
    #[serde(default)]
    pub timed_out: bool,
    /// 这一步是不是被外部取消信号（`cancel` token）终止的——跟 `timed_out` 互斥（不会
    /// 同时为 true，谁先触发算谁）。调用方据此决定退出码是 `Canceled`（用户取消）还是
    /// `LocalActionFailed`（超时/本地失败），28 号 §四这两条是不同的退出码语义。
    #[serde(default)]
    pub canceled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_hook_spec(script: Vec<Vec<&str>>, timeout_secs: u32) -> HookSpec {
        HookSpec {
            on: HookOn::Client,
            phase: HookPhase::After,
            script: script.into_iter().map(|argv| argv.into_iter().map(str::to_string).collect()).collect(),
            plugin: None,
            action: None,
            timeout_secs,
        }
    }

    #[test]
    fn plan_digest_for_确定性_同一个hookspec两次算出同一个摘要() {
        let spec = sample_hook_spec(vec![vec!["bash", "sign.sh"]], 1800);
        assert_eq!(plan_digest_for(&spec), plan_digest_for(&spec));
        assert!(plan_digest_for(&spec).starts_with("sha256:"));
    }

    #[test]
    fn plan_digest_for_script改变则摘要不同() {
        let a = sample_hook_spec(vec![vec!["bash", "sign.sh"]], 1800);
        let b = sample_hook_spec(vec![vec!["bash", "sign-v2.sh"]], 1800);
        assert_ne!(plan_digest_for(&a), plan_digest_for(&b));
    }

    #[test]
    fn plan_digest_for_timeout改变则摘要不同() {
        let a = sample_hook_spec(vec![vec!["bash", "sign.sh"]], 1800);
        let b = sample_hook_spec(vec![vec!["bash", "sign.sh"]], 60);
        // 反证：如果实现只哈希 script 忘了 timeout_secs，这里会错误地判成相等。
        assert_ne!(plan_digest_for(&a), plan_digest_for(&b), "timeout_secs 也是配置的一部分，改了摘要必须跟着变");
    }

    fn sample_context(on: HookOn, phase: HookPhase, result_dir: Option<&str>, artifact_state: ArtifactState) -> Context {
        Context {
            schema_version: CONTEXT_SCHEMA_VERSION,
            on,
            phase,
            task_name: Some("ios-device".into()),
            invocation_id: "inv_1".into(),
            attempt_id: "att_1".into(),
            job_id: Some("job_x".into()),
            execution_id: Some("exec_x".into()),
            project_root: "/Users/x/proj".into(),
            preceding_result: Some(PrecedingResult { status: Some("succeeded".into()), exit_code: Some(0), signal: None }),
            artifacts: vec![ArtifactRef {
                id: "art_1".into(),
                relative_path: "build/Forge.xcarchive".into(),
                path: "/Users/x/proj/.forge/local-actions/job_x/att_1/raw/build/Forge.xcarchive".into(),
                kind: ArtifactKind::File,
                size: 12345,
                digest: Some("sha256:deadbeef".into()),
            }],
            artifact_state,
            result_dir: result_dir.map(str::to_string),
            plan_digest: "sha256:planxyz".into(),
        }
    }

    #[test]
    fn context_序列化字段名是驼峰式且版本号是_1() {
        let ctx = sample_context(HookOn::Client, HookPhase::After, Some("/tmp/result"), ArtifactState::Verified);
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(json["schemaVersion"], 1);
        assert_eq!(json["on"], "client");
        assert_eq!(json["phase"], "after");
        assert_eq!(json["taskName"], "ios-device");
        assert_eq!(json["artifactState"], "verified");
        assert_eq!(json["resultDir"], "/tmp/result");
        assert_eq!(json["artifacts"][0]["relativePath"], "build/Forge.xcarchive");
        assert_eq!(json["artifacts"][0]["kind"], "file");
    }

    #[test]
    fn context_往返序列化不丢字段() {
        let ctx = sample_context(HookOn::Runner, HookPhase::Before, None, ArtifactState::None);
        let json = serde_json::to_string(&ctx).unwrap();
        let back: Context = serde_json::from_str(&json).unwrap();
        assert_eq!(ctx, back);
    }

    #[test]
    fn context_before槽的诚实边界_结果目录为空且产物列表可以是空() {
        // 类型本身不强制"before 必须 artifacts 为空/result_dir 为 None"——那是调用方
        // （执行核）的职责，这里只验证类型能诚实表达"确实是 None/空"这个状态，不会被
        // serde 悄悄补出一个非 None 的默认值。
        let mut ctx = sample_context(HookOn::Client, HookPhase::Before, None, ArtifactState::None);
        ctx.artifacts = vec![];
        ctx.job_id = None;
        ctx.execution_id = None;
        let json = serde_json::to_value(&ctx).unwrap();
        assert_eq!(json["resultDir"], serde_json::Value::Null);
        assert_eq!(json["artifacts"], serde_json::json!([]));
        assert_eq!(json["jobId"], serde_json::Value::Null);
    }

    #[test]
    fn step_result_字段与context共享的那一组一致() {
        let step = StepResult {
            on: HookOn::Client,
            phase: HookPhase::After,
            step_index: 0,
            exit_code: Some(0),
            signal: None,
            duration_ms: 1234,
            result_dir: Some("/tmp/result".into()),
            timed_out: false,
            canceled: false,
        };
        let json = serde_json::to_value(&step).unwrap();
        assert_eq!(json["stepIndex"], 0);
        assert_eq!(json["exitCode"], 0);
        assert_eq!(json["signal"], serde_json::Value::Null);
        assert_eq!(json["durationMs"], 1234);
        assert_eq!(json["timedOut"], false);
        assert_eq!(json["canceled"], false);
        let back: StepResult = serde_json::from_value(json).unwrap();
        assert_eq!(step, back);
    }

    /// `#[serde(default)]` 让旧格式（没有这两个字段）的 journal 仍能反序列化——这个功能
    /// 整体尚未发布，理论上不存在这样的旧文件，但加一条测试钉住这个属性的成本很低，且能
    /// 防止将来有人把 `default` 顺手删掉都不会被立刻发现。
    #[test]
    fn step_result_缺少timed_out与canceled字段时反序列化为false不是报错() {
        let json = serde_json::json!({
            "on": "client", "phase": "after", "stepIndex": 0,
            "exitCode": 0, "signal": null, "durationMs": 100, "resultDir": null,
        });
        let step: StepResult = serde_json::from_value(json).unwrap();
        assert!(!step.timed_out);
        assert!(!step.canceled);
    }

    #[test]
    fn write_to_dir_落盘的context_json能原样读回() {
        let dir = std::env::temp_dir().join(format!(
            "forge-hooks-context-write-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        // 目录本来就不存在——顺带验证 create_dir_all 这一步真的生效，不是只在已存在
        // 目录上测过（§㊸：更笨的实现——忘了 create_dir_all——在已存在目录上同样能通过）。
        assert!(!dir.exists(), "测试前提：目录不应预先存在");

        let ctx = sample_context(HookOn::Client, HookPhase::After, Some("/tmp/result"), ArtifactState::Verified);
        let path = ctx.write_to_dir(&dir).expect("写 context.json 失败");
        assert_eq!(path, dir.join("context.json"));

        let raw = std::fs::read_to_string(&path).expect("读回 context.json 失败");
        let back: Context = serde_json::from_str(&raw).expect("反序列化失败");
        assert_eq!(ctx, back);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn artifact_state三个取值的wire文本逐字符合文档命名() {
        assert_eq!(serde_json::to_value(ArtifactState::None).unwrap(), "none");
        assert_eq!(serde_json::to_value(ArtifactState::Candidate).unwrap(), "candidate");
        assert_eq!(serde_json::to_value(ArtifactState::Verified).unwrap(), "verified");
    }
}
