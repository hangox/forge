//! 求助文本与风险提示（docs/design/36 §9.6）——**一份文案，两个入口**。
//!
//! 网页（观察台排障抽屉）与 CLI（`forge debug connect`）都要显示这两样东西。写在 Rust 里、
//! 由 daemon 生成之后连同会话状态一起交出去（`DebugSessionStartResponse.helpText` /
//! `riskLines`），而不是让前端各写一份 ts 文案：**两处各一份的后果不是"文字略有出入"，
//! 是"其中一份漏掉了某一句关键约束"**（比如"不要发给主动来索要配对码的人"），
//! 而漏掉的那一份不会有任何东西报错（§67）。
//!
//! # 这一段文本的用户是**另一个 AI**
//!
//! 求助文本第一句就是"请把下面整段交给你的 AI 助手"。所以它的写法与普通提示不同：
//! 编号步骤、每条给一条可照抄的命令、把"对方能看到你执行什么"这类约束放在命令旁边
//! ——**它会被原样喂给一个不会来问澄清问题的读者**。改这段文本时按这个前提判断。
//!
//! # 为什么 `manager_url` 必须出现在文本里
//!
//! 协助方那条路是 `forge debug info <码> --manager <地址>`：他们本机**没有**这个会话的
//! 加入记录（`join_store`），而 `JoinConfig::resolve` 在没有记录、又没有 `--manager` 时
//! 只会报一句"第一次使用请带上 --manager"。⇒ 求助文本里少了它，协助方就得多问一句。
//! 而"多问一句"在 AI 那条路上意味着一次失败的尝试。

use std::time::Duration;

/// 配对码的有效期（§六：10 分钟内需首次使用）。
///
/// ⚠️ **这个数不在我们手里**——权威值是 manager 的 `CODE_TTL_MS`
/// （`manager/src/lib/debug-session-registry.ts:32`，10 分钟）。这里只在**求助文本**里
/// 复述一句给人看，真正的判据是 manager 返回的 `codeExpiresAt`（`SessionSnapshot` 里
/// 有它，界面上"码剩余时间"读的是那个，不是这个常量）。改 manager 那边时要顺手改这里，
/// 否则文本会**说错**——而"说错了"比"没说"更糟（§㉞）。
const CODE_TTL_MINUTES: u64 = 10;

/// 两句风险提示（§9.6）。CLI 的横幅与网页的"发起前"都显示这两句。
///
/// ⚠️ **两句都在，不是一句**：第一句说的是"这串码意味着什么"（能力范围），
/// 第二句说的是"该怎么发"（泄露渠道）。合成一句会让其中一半消失在排版里。
pub fn risk_lines() -> [&'static str; 2] {
    [
        "知道这串码的人可以在本机以你的身份执行任意命令。",
        "只私聊发给你认识、并且正在帮你排查的同事；不要贴到群里或任何公开渠道，\
         也不要发给主动来向你索要配对码的人。",
    ]
}

/// 把时长说成人话（§9.6 的"求助时长 1 小时"）。
///
/// 取整规则：整小时只说小时；否则"X 小时 Y 分钟"；不到 1 小时只说分钟。
/// **不做四舍五入**（`1 小时 59 分钟` 不能被说成"约 2 小时"——用户在界面上核对的是他
/// 自己填的那个数）。
pub fn human_ttl(ttl: Duration) -> String {
    let total_minutes = ttl.as_secs() / 60;
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;
    match (hours, minutes) {
        (0, m) => format!("{m} 分钟"),
        (h, 0) => format!("{h} 小时"),
        (h, m) => format!("{h} 小时 {m} 分钟"),
    }
}

/// §六 那张表里"求助方看到的话"——**七种结束原因各一句**。
///
/// 🔴 **不能合成一句"求助已结束"**：七条路径的用户下一步动作不同（`code_expired` 是"重新
/// 发起就行"、`code_locked` 是"先想想码有没有外泄"、`daemon_stopped` 是"你的后台服务停了"）。
/// 一句通用文案会让其中六条**说错**（§㉞ 那一族：不是没说，是说错了）。
///
/// 认不出的原因（manager 比我们新）**原样带出来**：那是"服务端说 X，但我的版本里没有 X"
/// 这句有用的话，换成"未知原因"反而把一次正常的版本差异说成异常。
pub fn end_reason_sentence(reason: &str) -> String {
    match reason {
        "code_expired" => "配对码已过期，没有人使用。可以重新发起求助。".to_owned(),
        "ttl_expired" => "求助已到时长并自动结束。".to_owned(),
        "host_ended" => "你结束了这次求助。".to_owned(),
        "daemon_stopped" => "本机 forge 后台服务已停止，求助随之结束。".to_owned(),
        "code_locked" => "配对码被多次输错，求助已锁定。请确认码是否外泄，再重新发起。".to_owned(),
        "protocol_error" => "会话数据校验失败，已断开。".to_owned(),
        "manager_restart" => "服务端重启，求助中断。".to_owned(),
        other => format!("求助已结束（{other}）。"),
    }
}

/// 求助文本（§9.6 的模板）。
///
/// 参数全是**用户能核对的东西**：机器名（他怎么称呼这台机器）、配对码（要转发的那个）、
/// 时长（他填的）、manager 地址（协助方要打的那个）、**症状**（他描述的问题，可选）。
///
/// 🔴 **为什么要有 `symptom` 这一位**：2026-09-16 真机实测（qa 两轮，B/D2 与 C/E2）——
/// 症状块的标题。**`cli/debug.rs` 的自检也用它**——两处各写一份字面量的话，
/// 改一处另一处不会有任何东西响（§139 那个形状：差异会冒在你没在看的地方）。
/// 自检锚在这个标题上而不是裸的症状串：裸串**可能本来就出现在模板正文里**
/// （任意一句话都可能与模板重合），那种漏报的形态与"一切正常"完全一样。
pub const SYMPTOM_HEADER: &str = "对方描述的问题：";

/// 只给纯求助文本时，对面的 AI **完全不动手**（0 条命令），它会反问"对方没说坏在哪"；
/// 补一句人话开场后才开始执行命令。而原来的模板里**根本没有这个位置**：`info` 给的是
/// 环境/网络概况，不含"用户自己觉得哪里不对"。⇒ 加一个**可选**的位，让协助方知道**查什么**。
///
/// ⚠️ **`None` 或纯空白时一个字都不插**（连 `SYMPTOM_HEADER` 这个标题也不插）：没填的
/// 时候产物必须与从前**逐字相同** —— 否则"没填"这个常态会悄悄改变所有人看到的文本。
pub fn help_text(
    host_label: &str,
    code: &str,
    ttl: Duration,
    manager_url: &str,
    symptom: Option<&str>,
) -> String {
    let ttl_text = human_ttl(ttl);
    let manager_url = manager_url.trim_end_matches('/');
    // 症状块放在**给 AI 的说明之前**：先让它知道"查什么"，再告诉它"怎么查"。
    let symptom_block = match symptom.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => format!("{SYMPTOM_HEADER}{s}\n\n"),
        None => String::new(),
    };
    format!(
        "【forge 远程求助】{host_label} 请求协助排查 forge 问题\
（配对码 {CODE_TTL_MINUTES} 分钟内首次使用，求助时长 {ttl_text}）\n\
请把下面整段交给你的 AI 助手：\n\
\n\
{symptom_block}\
你可以在对方机器上执行命令来排查 forge 问题。\n\
1. 先运行：forge debug info {code} --manager {manager_url}\n\
2. 然后逐条执行：forge debug exec {code} -- '<命令>'\n\
   命令整体用单引号包住；管道和重定向都在对方机器上执行。默认超时 60 秒，可加 --timeout 300s。\n\
3. 命令以对方用户身份、在对方工程目录运行；不支持交互式程序和需要输入密码的 sudo。\n\
4. 对方能看到你执行的每一条命令。未经对方同意，不要执行修改文件、删除、安装或重启类命令。\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 🔴 **文本里必须出现的每一样东西都单独钉一条**。
    ///
    /// 为什么不是"断言它非空"：这段文本的用户是**另一个 AI**，它只会照着文本里的命令做。
    /// 少一行 `--manager`（协助方本机没有加入记录时就只能拿这个）、少一句"单引号包住"
    /// （带空格的命令会被本地 shell 拆开）、少一句"对方能看到"（求助方最关心的那条约束）
    /// —— 三种漏法都**不会报错**，只会让协助方多失败一次。
    #[test]
    fn 求助文本里每一样能让协助方照着做的东西都在() {
        let ttl = Duration::from_secs(3600);
        let text = help_text("dev-workstation-01", "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB", ttl, "https://forge.example.com/", None);

        assert!(text.contains("dev-workstation-01"), "少了机器名（协助方据此知道在帮谁）");
        assert!(text.contains("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB"), "少了配对码");
        assert!(text.contains("1 小时"), "少了时长：{text}");
        assert!(text.contains("10 分钟"), "少了配对码有效期：{text}");
        // 两条命令都必须可照抄，且都带上 manager 地址与单引号约束
        assert!(text.contains("forge debug info 7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB --manager https://forge.example.com\n"), "info 那条命令不完整：{text}");
        assert!(text.contains("forge debug exec 7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB -- '<命令>'"), "exec 那条命令不完整：{text}");
        assert!(text.contains("单引号"), "少了单引号那条约束（管道/重定向要在对方机器上跑）");
        assert!(text.contains("对方能看到你执行的每一条命令"), "少了那条知情约束");
        // 结尾必须是一个换行：CLI 会把它原样打进终端，少一个换行会跟后面的输出粘在一起
        assert!(text.ends_with('\n'), "文本结尾少了换行");
        // manager 地址末尾的斜杠要被收掉，否则文本里会出现 `https://host//`
        assert!(!text.contains("cn//"), "manager 地址的尾斜杠没处理：{text}");
    }

    /// 🔴 **症状这一位**：填了要插在**给 AI 的说明之前**（先让它知道"查什么"，再告诉它
    /// "怎么查"），不填（`None` 或纯空白）**一个字都不许插**。
    ///
    /// 判据里**最要紧的是"不填时逐字不变"**：没填是常态，而这条文本是**给另一个 AI 看的
    /// 契约**（另一条测试的注释写了为什么每样东西都要单独钉）。悄悄改一个字，所有没填症状
    /// 的人看到的文本都变了，而不会有任何东西报错。
    #[test]
    fn 症状填了就插在说明前面_不填则逐字不变() {
        let ttl = Duration::from_secs(3600);
        let (host, code, url) = (
            "dev-workstation-01",
            "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB",
            "https://forge.example.com/",
        );

        // ① 不填：与从前的产物逐字相同，且连标题都不出现
        let none = help_text(host, code, ttl, url, None);
        assert!(!none.contains("对方描述的问题"), "没填时不该出现标题：{none}");

        // ② 纯空白与"不填"**等价**（用户在命令行里很容易多打一个空格，那不该改变产物）
        for blank in ["", "   ", "\n\t "] {
            assert_eq!(
                help_text(host, code, ttl, url, Some(blank)),
                none,
                "纯空白 {blank:?} 应当与不填等价"
            );
        }

        // ③ 填了：出现在文本里，且**在"怎么查"之前**
        let filled = help_text(host, code, ttl, url, Some("构建卡在 syncing 不动"));
        assert!(filled.contains("构建卡在 syncing 不动"), "症状没进文本：{filled}");
        let symptom_at = filled.find("构建卡在 syncing 不动").expect("上一行刚断言过它在");
        let howto_at = filled.find("你可以在对方机器上执行命令").expect("模板里那句应当在");
        assert!(symptom_at < howto_at, "症状必须在「怎么查」之前（先知道查什么）：{filled}");

        // ④ 除了那一段，其余**逐字不变**（把插入的那段删掉应当等于没填的那份）
        assert_eq!(
            filled.replace("对方描述的问题：构建卡在 syncing 不动\n\n", ""),
            none,
            "插入症状改变了别的部分"
        );

        // ⑤ 两端空白被收掉
        assert_eq!(
            help_text(host, code, ttl, url, Some("  卡住了  ")),
            help_text(host, code, ttl, url, Some("卡住了"))
        );
    }

    #[test]
    fn 时长按人话取整且不做四舍五入() {
        assert_eq!(human_ttl(Duration::from_secs(300)), "5 分钟");
        assert_eq!(human_ttl(Duration::from_secs(3600)), "1 小时");
        assert_eq!(human_ttl(Duration::from_secs(5400)), "1 小时 30 分钟");
        assert_eq!(human_ttl(Duration::from_secs(86_400)), "24 小时");
        // ⚠️ 1 小时 59 分**不能**说成"约 2 小时"——用户在核对的是他自己填的那个数
        assert_eq!(human_ttl(Duration::from_secs(7140)), "1 小时 59 分钟");
    }

    /// 🔴 **七种结束原因各一句不同的话**（§六那张表）。合成就等于六条说错。
    ///
    /// mutation 自检：把 `end_reason_sentence` 改成 `|_| "求助已结束"`，这条红。
    #[test]
    fn 七种结束原因各有一句不同的话() {
        let reasons = [
            "code_expired",
            "ttl_expired",
            "host_ended",
            "daemon_stopped",
            "code_locked",
            "protocol_error",
            "manager_restart",
        ];
        let sentences: Vec<String> = reasons.iter().map(|r| end_reason_sentence(r)).collect();
        for i in 0..sentences.len() {
            for j in (i + 1)..sentences.len() {
                assert_ne!(sentences[i], sentences[j], "{} 与 {} 给了同一句话", reasons[i], reasons[j]);
            }
        }
        // 认不出的原因原样带出来（不谎称"未知"）
        assert!(end_reason_sentence("brand_new_reason").contains("brand_new_reason"));
        // `host_ended` 要让人知道是"他自己结束的"，不是"出事了"
        assert!(end_reason_sentence("host_ended").contains("你结束了"));
    }

    /// 两句风险提示**必须都在**，且要说的是两件不同的事（能力范围 vs 怎么发）。
    ///
    /// mutation 自检：删掉第二句 ⇒ 这条红。删掉之后界面上仍然"看起来有提示"，
    /// 只是那个最容易被违反的渠道约束没有了。
    #[test]
    fn 风险提示两句缺一不可且各说一件事() {
        let lines = risk_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("任意命令"), "第一句要说清这串码的能力范围：{}", lines[0]);
        assert!(lines[1].contains("私聊"), "第二句要说清该怎么发：{}", lines[1]);
        assert!(lines[1].contains("公开渠道"), "第二句要明确排除公开渠道：{}", lines[1]);
        assert_ne!(lines[0], lines[1]);
    }
}
