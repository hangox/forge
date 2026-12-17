//! 配对码：`7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB`（docs/design/36 §5.1）。
//!
//! 结构 = **6 位 sid + 25 位密钥**，共 31 个 Crockford Base32 字符：
//!
//! ```text
//! 7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB
//! └ sid ┘└──────── 密钥 25 位（125 bit）────┘
//! ```
//!
//! - **sid** 由 manager 生成、在活跃会话中唯一，只用来定位会话，**不承担保密**（它会进
//!   manager 的库表、可能进日志）。
//! - **密钥**由求助方 daemon 用系统随机数生成，**永远不发给 manager**——它是整个"manager
//!   看不到内容"的前提（§5.2：manager 只拿到 verifier 的哈希，verifier 与连接密钥由不同
//!   上下文派生，从前者推不出后者）。
//!
//! ## 两个刻意的决定，改之前先读
//!
//! **① 字母表不含 `I L O U`。** Crockford Base32 的标准选择，砍掉四个最容易与 `1`/`0`
//! 相混的字母。这个码要被人**口头念、手工抄进 IM**，抄错的代价是配对失败后重来一轮，
//! 所以从字母表上就砍掉，而不是指望抄的人仔细。
//!
//! **② 解析只忽略大小写和连字符，不认 Crockford 的"别名"（`I`/`L`→`1`、`O`→`0`）。**
//! Crockford 规范建议解码时接受这几个别名，这里**刻意不实现**：生成端不可能产出这四个
//! 字母，所以它们出现一定是抄错了——此时**响亮报错**（`DEBUG_CODE_INVALID`，让对方重念一遍）
//! 优于静默改写成"一个等价但不同的码"。静默接受会让"我抄错了"这个事实**在两端都消失**，
//! 而这正是本仓库反复记的那类"错了但什么都不响"（§㊽）。见 `parse` 的注释。
//!
//! ## 密钥的字节表示
//!
//! 25 个字符 × 5 bit = 125 bit，**不能被 8 整除**。任何"打包进 16 字节"的方案都要额外
//! 规定 3 个补位 bit 怎么办，而那个约定一旦两端不一致，**症状是"配对失败"而不是"格式
//! 错误"**——最难查的一类。所以这里不做打包：**密钥的规范字节表示就是它那 25 个 ASCII
//! 字符**（`SecretKey::as_bytes()`），KDF 直接吃这 25 字节。两端都是我们自己，这是唯一
//! 不需要额外约定的表示。

use rand::Rng;

use thiserror::Error;

/// Crockford Base32 字母表：32 个字符，**不含 `I` `L` `O` `U`**。
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// sid 长度（字符数）。30 bit。
pub const SID_LEN: usize = 6;
/// 密钥长度（字符数）。125 bit。
pub const KEY_LEN: usize = 25;
/// 去掉连字符之后的码总长度。
pub const CODE_LEN: usize = SID_LEN + KEY_LEN;

/// 密钥的熵（bit）——125。文档 §5.1 明写"125 bit"，改动这个数等于改动安全等级。
pub const KEY_BITS: usize = KEY_LEN * 5;

/// 一对配对码里的**密钥**部分。**Debug 刻意不打印内容**（见下面的 impl）。
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    /// 规范字节表示——25 个 Crockford Base32 ASCII 字符。见模块头"密钥的字节表示"。
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 从已有字符构造（解析路径用）。只做字母表/长度校验，不做大小写转换——调用方
    /// （`parse`）已经规范化过了。
    fn from_normalized(s: String) -> Result<Self, CodeError> {
        if s.len() != KEY_LEN {
            return Err(CodeError::WrongLength {
                got: s.len(),
                expected: CODE_LEN,
            });
        }
        if let Some((idx, ch)) = first_bad_char(&s) {
            return Err(CodeError::BadChar {
                ch,
                // 这里的下标是**整个码**里的下标，所以要把 sid 那 6 位补回去，
                // 否则用户按位置去数自己抄的那串字符会对不上（多 6 位）。
                index: SID_LEN + idx,
            });
        }
        Ok(Self(s))
    }
}

/// 🔴 **刻意手写 Debug，不派生。**
///
/// 密钥只存在于求助方与协助方两端，它一旦被打进日志就等于泄露给了日志的收集方
/// （manager、CI 归档、终端回滚缓冲、崩溃报告）。派生 `Debug` 会让任何一个
/// `tracing::debug!("{:?}", code)`、任何一次 `dbg!`、任何一个 `#[derive(Debug)]` 的上层
/// 结构体在**没人有意打印它**的情况下把它带出去。手写之后，这条泄露路径从"要人记得别打"
/// 变成"结构上打不出来"（§㊽ 第 3 档：**让它连犯都犯不了**）。
///
/// ⚠️ 同样刻意**不实现 `Display`**：`Display` 会被 `format!("{}")`、`anyhow`/`thiserror`
/// 的 `{err}` 插值、`context()` 链自动调用，比 `Debug` 更容易在无意间触发。
impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(<redacted>)")
    }
}

/// 解析失败的原因。**每一种都要能给用户一句能照着做的提示**：
/// "重念一遍"（BadChar）和"这码短了一截"（WrongLength）是两种不同的动作。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CodeError {
    #[error("配对码长度不对：去掉连字符后应为 {expected} 个字符，实际 {got} 个")]
    WrongLength { got: usize, expected: usize },

    #[error("配对码第 {index} 个字符 `{ch}` 不是合法的 Crockford Base32 字符（字母表不含 I L O U）")]
    BadChar { ch: char, index: usize },
}

/// 一个完整的配对码（sid + 密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct PairCode {
    sid: String,
    key: SecretKey,
}

impl PairCode {
    /// 由 sid 与本地生成的密钥拼成完整的码。
    ///
    /// 🔴 **2026-09-16 订正：这里原本写的是"由 manager 返回的 sid"**——§5.1 订正之后
    /// **sid 也由本机生成**（verifier 就派生自它，两者必须一起到 manager，所以它不可能
    /// 反过来由 manager 给）。传进来的 sid 因此有两个来源：本机 `generate_sid()`，
    /// 或**协助方命令行上那串码里的人提供的 sid**（`PairCode::parse`）。
    ///
    /// sid 的合法性**仍然要在这里校验**：它是**外部输入**（用户的命令行），不能假设它
    /// 一定是 6 个合法字符：拼出一个非法字符的码，症状是协助方那边"码不对"，而根因在
    /// 求助方这一侧，跨机器排查。这里挡住之后，错误停在产生它的地方。
    pub fn new(sid: &str, key: SecretKey) -> Result<Self, CodeError> {
        Ok(Self {
            sid: parse_sid(sid)?,
            key,
        })
    }

    pub fn sid(&self) -> &str {
        &self.sid
    }

    pub fn key(&self) -> &SecretKey {
        &self.key
    }

    /// 人可读的形态：`7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB`。
    ///
    /// sid 之后**每 5 个字符一组**。分组只为好念好抄，`parse` 完全不依赖分组位置。
    pub fn format(&self) -> String {
        let k = self.key.as_str();
        let mut out = String::with_capacity(CODE_LEN + 6);
        out.push_str(&self.sid);
        for chunk in k.as_bytes().chunks(5) {
            out.push('-');
            // 走到这里每个字符都已在 ALPHABET 里（构造函数校验过），ASCII 安全。
            out.push_str(std::str::from_utf8(chunk).expect("密钥是 ASCII"));
        }
        out
    }

    /// 解析用户给的那串码。**忽略大小写与连字符**，其余一律严格。
    pub fn parse(input: &str) -> Result<Self, CodeError> {
        let normalized = normalize(input);
        if normalized.len() != CODE_LEN {
            return Err(CodeError::WrongLength {
                got: normalized.len(),
                expected: CODE_LEN,
            });
        }
        if let Some((index, ch)) = first_bad_char(&normalized) {
            return Err(CodeError::BadChar { ch, index });
        }
        let (sid, key) = normalized.split_at(SID_LEN);
        Ok(Self {
            sid: sid.to_owned(),
            key: SecretKey::from_normalized(key.to_owned())?,
        })
    }
}

/// 🔴 **同样手写**：`PairCode` 里含密钥，派生 Debug 会把密钥一起带出去。
impl std::fmt::Debug for PairCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // sid 可以打（它本来就会进 manager 的库表与日志），密钥不行。
        f.debug_struct("PairCode")
            .field("sid", &self.sid)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// 生成一段 125 bit 的随机密钥。
///
/// **逐字符取 5 bit**，而不是"取 16 字节再转 base32"——后者是 128 bit，转成 25 个字符
/// 时要丢掉 3 bit，而"丢掉哪 3 bit"又是一个两端必须一致的约定（见模块头"密钥的字节表示"）。
/// 逐字符取值让熵恰好等于 `KEY_BITS`，没有约定可错。
pub fn generate_secret_key() -> SecretKey {
    let mut rng = rand::rng();
    let s: String = (0..KEY_LEN)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
       .collect();
    SecretKey(s)
}

/// 生成 6 位 sid。**生产路径上 sid 由 manager 生成**（§5.1），这个函数是给测试与假中继
/// 用的——它们需要一个形态合法的 sid，而"测试里手写一串常量"会让"sid 长度变了"这类
/// 协议改动在测试侧静默漂移。
pub fn generate_sid() -> String {
    let mut rng = rand::rng();
    (0..SID_LEN)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

/// 校验一个**裸 sid**（只有那 6 位，没有密钥），返回规范化后的形态。
///
/// # 为什么需要一个专门入口，而不是让每个调用方自己查一遍
///
/// sid 的来源分两类，两类都不可信：
/// * `PairCode::new` 里它是**求助方本机生成的**（`generate_sid`）或**协助方命令行上那串码
///   里的**（2026-09-16 订正：此处原文写的是"manager 回的"，那条随 §5.1 一起作废）；
/// * `join_store` 里它是**协助方的命令行参数**（更外部）——而那里 sid **直接参与文件名**，
///   一个不校验的 sid 等于一条路径穿越（`../../…`）。文件名拼接之后再校验就晚了。
///
/// 两处各写一遍"长度 6 + 字符在字母表里"必然长出两种错法（§67），所以这里做成**唯一实现**，
/// `PairCode::new` 与 `join_store` 都调它。
///
/// ⚠️ 长度报的是 `CODE_LEN`（31）而不是 6：这个函数的报错文案会原样落到用户眼前，而用户手上
/// 拿的是一整串 31 位的码——告诉他"应当是 31 个字符"他才能对上自己抄的那串。
pub fn parse_sid(input: &str) -> Result<String, CodeError> {
    let normalized = normalize(input);
    if normalized.len() != SID_LEN {
        return Err(CodeError::WrongLength {
            got: normalized.len(),
            expected: CODE_LEN,
        });
    }
    if let Some((idx, ch)) = first_bad_char(&normalized) {
        return Err(CodeError::BadChar { ch, index: idx });
    }
    Ok(normalized)
}

/// 去掉连字符与空白、转大写。
///
/// **空白也一起去掉**：这个码是从 IM 里复制出来的，前后带换行/空格是常态，而"多了个换行
/// 就说码不对"会让用户去数那 31 个字符——那是最不该消耗在用户身上的时间。
fn normalize(input: &str) -> String {
    input
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// 返回第一个不在字母表里的字符，以及它在**整串里的第几个位置**。
///
/// **下标是 1-based**：这个值最终原样进用户看到的错误文案（"第 7 个字符 `O` 不合法"），
/// 而人是按"第几个"去数自己抄的那串字符的。内部用 0-based、显示时再加一的写法在这条
/// 路径上没有好处——只多一次"这里要不要 +1"的判断。
///
/// 🔴 **`!c.is_ascii()` 那半不是冗余，它挡的是一整类静默错误**（2026-09-16 reviewer 复核时
/// 实测抓出）。`ALPHABET` 是 `&[u8]`，所以这里必须把 `char` 转成字节才能查——而
/// **`char as u8` 是截断**，不是"转换失败"。任何低字节恰好落在字母表里的多字节字符都会
/// **被当成合法字符放行**：`'İ'`(U+0130) 截断成 `0x30` = `'0'`、`'Ł'`(U+0141) → `'A'`、
/// `'Ŋ'`(U+014A) → `'J'`（实测）。两个后果都很难查：
///   ① 那串码会被**接受**，而它的 KDF 输入跟生成端（只产字母表内字符）不同 ⇒ 本地说
///      "格式没问题"、manager 说 "配对码不正确"——正是模块头说的那类最难查的失效；
///   ② 长度校验用的是 `s.len()`（**字节**）而 `split_at(SID_LEN)` 按**字节**切，
///      一个多字节字符横跨第 6 字节时 `split_at` 会 panic（切在字符中间）。
/// 要求 ASCII 之后，字节长度与字符个数重新相等，上面两条一起消失。
///
/// ⚠️ 因此"返回的下标是第几个字符"这个说法才成立：第一个坏字符之前的所有字符都必然是
/// ASCII（每个 1 字节）⇒ 它的字节下标恰好等于它的字符位次。
fn first_bad_char(s: &str) -> Option<(usize, char)> {
    s.char_indices()
        .find(|(_, c)| !c.is_ascii() || !ALPHABET.contains(&(*c as u8)))
        .map(|(idx, c)| (idx + 1, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 往返_格式与解析互为逆运算() {
        let sid = "7KQ2MZ";
        let key = SecretKey("H4X9P2MCQA8RTVWY3NEK6DJQB".to_owned());
        let code = PairCode::new(sid, key.clone()).expect("构造失败");
        assert_eq!(code.format(), "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB");

        let parsed = PairCode::parse(&code.format()).expect("解析自己生成的码失败");
        assert_eq!(parsed.sid(), sid);
        assert_eq!(parsed.key(), &key);
    }

    #[test]
    fn 解析_忽略大小写与连字符与空白() {
        let canonical = "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB";
        for variant in [
            "7kq2mz-h4x9p-2mcqa-8rtvw-y3nek-6djqb",
            "7KQ2MZH4X9P2MCQA8RTVWY3NEK6DJQB", // 完全没有连字符
            "  7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB\n", // IM 复制出来的前后空白
            "-7KQ2MZ--H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB-", // 多余连字符
        ] {
            let got = PairCode::parse(variant)
                .unwrap_or_else(|e| panic!("变体 {variant:?} 应当能解析，实际 {e}"));
            assert_eq!(got.format(), canonical, "变体 {variant:?} 规范化后应当一致");
        }
    }

    /// 🔴 这条是模块头决定 ② 的反证：**不许**静默把 `I`/`L`/`O`/`U` 当成 `1`/`1`/`0`
    /// 之类接受。生成端产不出这四个字母，它们出现就是抄错了，必须响亮失败。
    ///
    /// mutation 自检：把 `first_bad_char` 改成"先做别名替换再校验"（Crockford 的宽容解码），
    /// 这条会红，而上面那条"忽略大小写"仍然绿——两条测的是不同的东西。
    #[test]
    fn 解析_拒绝字母表外的字符而不是静默改写成别名() {
        // 逐个试四个"最容易和数字抄混"的字母：它们都不在字母表里，生成端产不出它们
        // ⇒ 出现即抄错 ⇒ 必须响亮报错，不能被静默改写成 1/0 之后照样配对上。
        for ch in ['I', 'L', 'O', 'U'] {
            let mut s = String::from("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB");
            // 规范化之后第 7 个字符（sid 那 6 位之后的第一个）。格式化串里下标 6 是第一个
            // 连字符，所以这个字符在**下标 7**。
            s.replace_range(7..8, &ch.to_string());
            assert!(
                matches!(PairCode::parse(&s), Err(CodeError::BadChar { ch: got, .. }) if got == ch),
                "字母 {ch} 不在字母表里，必须报 BadChar({ch})，实际：{:?}",
                PairCode::parse(&s)
            );
        }

        // 正对照：**同一个位置**放一个合法字符时必须能解析。没有这一条，上面那个循环
        // 连"什么都拒"的错误实现也能通过（§㊸：先问有没有更笨的实现也能过我这条验收）。
        let mut ok = String::from("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB");
        ok.replace_range(7..8, "1");
        assert!(PairCode::parse(&ok).is_ok(), "正对照失败：合法字符也被拒了");

        // index 的语义是【规范化之后、1-based】——错误文案里要能对得上用户手数的那串字符。
        let mut with_o = String::from("7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB");
        with_o.replace_range(7..8, "O");
        assert_eq!(
            PairCode::parse(&with_o),
            Err(CodeError::BadChar { ch: 'O', index: 7 }),
            "index 必须是规范化之后 1-based 的位置"
        );
    }

    /// 🔴 **非 ASCII 字符必须被拒——`char as u8` 的截断不会替我们拒**（MUT 反证）。
    ///
    /// 这条测试的存在理由是它抓到过一个真缺陷（2026-09-16 reviewer 复核实测）：`ALPHABET`
    /// 是 `&[u8]`，查表必须先 `*c as u8`，而那是**截断**。几个拉丁扩展字符的低字节恰好落在
    /// 字母表里：`'İ'`(U+0130)→`0x30`/`'0'`、`'ı'`(U+0131)→`'1'`、`'Ł'`(U+0141)→`'A'`、
    /// `'Ŋ'`(U+014A)→`'J'`。它们会被**当成合法字符放行**。
    ///
    /// 两个可复现后果，本测试各钉一个（两个输入都是**规范化后恰好 31 字节**，因为这正是
    /// 长度闸能通过的那种输入）：
    ///   ① 多字节字符横跨第 6 字节 ⇒ `split_at(6)` 会 panic（切在字符中间）；
    ///   ② 多字节字符落在密钥区 ⇒ `parse` 返回 `Ok`，而那个码的 KDF 输入跟生成端不同
    ///      ——本地校验说"格式对"、manager 说"码不对"，正是模块头要防的那类失效。
    ///
    /// ⚠️ 这条测试名里带 `MUT 反证`：把 `first_bad_char` 的 `!c.is_ascii() ||` 删掉，
    /// 它必须变红。**别把它和"断言密文不同"那类测试放在一起看**——它测的是"这个字符被
    /// 拒了没有"这个二元事实，只有是/否两态。
    #[test]
    fn 解析_拒绝非_ascii字符_mut_反证() {
        // 25 个合法字符的素材，按需截断出"恰好 31 字节"的输入。**长度在这里是承重的**：
        // 长度闸过不去的话，两条用例都会在到达字符校验之前就返回 WrongLength，
        // 于是它们**测不到字符校验**（这正是"探针坏了和被测对象坏了同形"的那种写法）。
        const SUF: &str = "H4X9P2MCQA8RTVWY3NEK6DJQB";
        let byte_len = |s: &str| s.len();

        // ① 横跨字节 6：5 个合法字符 + 'İ'(2 字节) + 24 个合法字符 = 31 字节
        let straddling = "7KQ2M".to_owned() + "İ" + &SUF[..24];
        assert_eq!(byte_len(&straddling), 31, "构造前提：规范化后恰好 31 字节");
        let outcome = std::panic::catch_unwind(|| PairCode::parse(&straddling));
        assert!(outcome.is_ok(), "不能 panic —— 这是用户从 IM 里粘进来的那串码");
        assert!(
            matches!(outcome.unwrap(), Err(CodeError::BadChar { ch: 'İ', index: 6 })),
            "必须报 BadChar('İ') 且在规范化后第 6 位"
        );

        // ② 落在密钥区：6 个合法字符 + 'İ' + 23 个合法字符 = 31 字节
        //    **这一支比 ① 更危险**：不 panic、只是静默接受一个 KDF 输入不对的码。
        let in_key = "7KQ2MZ".to_owned() + "İ" + &SUF[..23];
        assert_eq!(byte_len(&in_key), 31, "构造前提：规范化后恰好 31 字节");
        assert!(
            matches!(PairCode::parse(&in_key), Err(CodeError::BadChar { ch: 'İ', index: 7 })),
            "非 ASCII 必须被拒；放行它就是接受了一个两端派生结果不同的码，实际：{:?}",
            PairCode::parse(&in_key)
        );

        // 正对照：同一位置换成一个**合法 ASCII** 字符，必须解析成功。
        // 没有这一条，"把整串都拒掉"这个更笨的实现也能通过上面两条（§㊸）。
        // ⚠️ 这里是 `[..24]` 而不是 ② 的 `[..23]`：② 的 31 是**字节**（'İ' 占 2 个），
        // 这里是 31 个**字符**。取错一个数会让这条正对照变成"码太短"，红在一个跟
        // 本测试主题无关的断言上（实测过一次）。
        let ok = "7KQ2MZ".to_owned() + "H" + &SUF[..24];
        assert_eq!(ok.len(), 31, "构造前提：31 个 ASCII 字符");
        assert!(PairCode::parse(&ok).is_ok(), "正对照失败：合法字符也被拒了");
    }

    #[test]
    fn 解析_长度不对时给出实际长度() {
        // 少一个字符：错误信息里要带真实长度，否则用户不知道自己少抄了几个。
        let short = "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQ";
        match PairCode::parse(short) {
            Err(CodeError::WrongLength { got, expected }) => {
                assert_eq!(got, CODE_LEN - 1);
                assert_eq!(expected, CODE_LEN);
            }
            other => panic!("应当报 WrongLength，实际 {other:?}"),
        }
    }

    /// `parse_sid` 是 `join_store` 拼文件名之前的**唯一**校验点，所以这里要连同
    /// "什么东西进不了文件名"一起钉住。
    ///
    /// 🔴 最该看的是路径穿越那一组：`join_store` 用 sid 拼 `~/.forge/debug-joins/<sid>.json`，
    /// 而 sid 是**协助方从命令行给的外部输入**。放行 `..` 或 `/` 就等于让一次 `forge debug info`
    /// 写到用户家目录之外——而它**不会报错**，只会安静地写到别处（§㊽ 那一族）。
    /// 这里不依赖"调用方会过滤"：`parse_sid` 只放行字母表内的 6 个字符，`/`、`.`、`-` 全不在表里。
    #[test]
    fn parse_sid_只放行字母表内的六位() {
        assert_eq!(parse_sid("7kq2mz").expect("小写应当被规范化"), "7KQ2MZ");
        assert_eq!(parse_sid(" 7KQ2MZ ").expect("空白应当被忽略"), "7KQ2MZ");

        // 路径穿越：这三种都必须被拒。`.`/`/`-` 都不在 ALPHABET 里。
        for evil in ["..", "../..", "ab/cd/", "a.b.c.", "ABCDEF/"] {
            assert!(
                parse_sid(evil).is_err(),
                "🔴 {evil:?} 被 parse_sid 放行了——它会被拼进 join_store 的文件名"
            );
        }
        // 正对照：长度对、字符合法时必须过（否则上面那组"什么都拒"也能通过，§㊸）
        assert!(parse_sid("ABCDEF").is_ok());

        // 非 ASCII 同样在这一层被挡住（`char as u8` 截断那一族走的是 `first_bad_char`）
        assert!(parse_sid("ABCDEİ").is_err());
    }

    #[test]
    fn 生成的密钥满足长度与字母表约束() {
        for _ in 0..64 {
            let k = generate_secret_key();
            assert_eq!(k.as_str().len(), KEY_LEN);
            assert!(first_bad_char(k.as_str()).is_none(), "密钥里有字母表外的字符");
            assert_eq!(k.as_bytes().len(), KEY_LEN, "as_bytes 应当是 25 个 ASCII，不是打包后的字节");
        }
        for _ in 0..64 {
            let sid = generate_sid();
            assert_eq!(sid.len(), SID_LEN);
            assert!(first_bad_char(&sid).is_none());
        }
    }

    #[test]
    fn 生成的密钥不重复() {
        let a = generate_secret_key();
        let b = generate_secret_key();
        assert_ne!(a, b, "两次生成的密钥相同（熵源坏了？）——125 bit 空间下这不可能偶然发生");
    }

    /// 🔴 **Debug 不许泄露密钥。**
    ///
    /// mutation 自检：把 `impl Debug for SecretKey` 删掉、改成 `#[derive(Debug)]`，
    /// 这条立刻红——它是"密钥进日志"这条泄露路径上唯一会响的东西。
    #[test]
    fn debug_不打印密钥内容() {
        let key = SecretKey("H4X9P2MCQA8RTVWY3NEK6DJQB".to_owned());
        let rendered = format!("{key:?}");
        assert_eq!(rendered, "SecretKey(<redacted>)");
        assert!(
            !rendered.contains("H4X9P"),
            "Debug 输出里出现了密钥内容：{rendered}"
        );

        let code = PairCode::new("7KQ2MZ", key).expect("构造失败");
        let rendered = format!("{code:?}");
        assert!(rendered.contains("7KQ2MZ"), "sid 应当可见（它本来就会进日志）");
        assert!(
            !rendered.contains("H4X9P"),
            "PairCode 的 Debug 里出现了密钥内容：{rendered}"
        );
    }

    /// `new` 会校验外部传进来的 sid——manager 回的 sid 是外部输入。
    #[test]
    fn 构造时校验_sid_合法性() {
        let key = || SecretKey("H4X9P2MCQA8RTVWY3NEK6DJQB".to_owned());
        assert!(PairCode::new("7KQ2MZ", key()).is_ok());
        assert!(matches!(
            PairCode::new("7KQ2", key()),
            Err(CodeError::WrongLength { .. })
        ));
        // `O` 不在字母表里
        assert!(matches!(
            PairCode::new("7KQ2MO", key()),
            Err(CodeError::BadChar { ch: 'O', .. })
        ));
    }
}
