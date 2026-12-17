//! `debug_session` 的固定测试向量（docs/design/36 §14）。
//!
//! # 这个文件在防什么
//!
//! 配对码的解析、KDF 的派生、nonce 的字节布局、帧的类型字节——**这些全都"改错了不报错"**：
//! 两端同时改（比如把 `4 字节 0 ‖ 8 字节大端计数器` 写成小端），握手照样成功、密文照样解得开，
//! 只有当新旧版本混跑、或者将来某个第三方实现要对接时才会炸，而那时现场早就没了。
//!
//! 向量把"当前这套字节"**冻在文件里**。任何改动只要动了这些字节，这个文件的断言就会红。
//!
//! # 诚实边界：向量是"冻住现状"，不是"证明它对"
//!
//! 这些值是用本仓库的实现生成的（跑 `cargo test -p forge-client --test debug_session_vectors
//! 生成测试向量 -- --ignored`）。**"我按我自己生成的值自测"这件事本身不产生正确性证据**。
//!
//! 所以密文那一组额外做过一次**独立实现交叉验证**：用 pycryptodome（另一套 ChaCha20-Poly1305
//! 实现，与 Rust 侧无任何共享代码）按同样的 nonce/AAD 布局重算，逐字节比对通过。命令见
//! JSON 里的 `cross_check` 字段。**BLAKE3 的派生那几组没有独立验证过**——本机没有第二个
//! BLAKE3 实现（`b3sum` 未安装），它们目前只是"冻结"，不是"被外部确认过"。这一点必须写明，
//! 否则下一个人会把整个文件当成"已经交叉验证过的"。

use forge_client::debug_session::code::PairCode;
use forge_client::debug_session::crypto::{
    derive_conn_key, derive_verifier, ConnCrypto, ConnId, Direction, Role,
};
use forge_client::debug_session::frame::{
    encode_host_frame, ErrorMessage, ExitPayload, Frame, InfoPayload,
};

/// 固定的测试用码（sid + 密钥都是写死的，不用随机值——向量必须可复现）。
const TEST_CODE: &str = "7KQ2MZ-H4X9P-2MCQA-8RTVW-Y3NEK-6DJQB";
/// 固定的 connId：0x00..0x0F。
const TEST_CONN: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

fn vectors_path() -> std::path::PathBuf {
    // 🔴 **写成一行是刻意的，不要"整理"成多行或换成 `concat!`。**
    // `scripts/ci` 的 repo-read-refs 守卫逐行扫"读仓库文件"的引用：它认得出
    // 「同一行里既有 CARGO_MANIFEST_DIR、又有指向字面量的路径拼接」这种形态，
    // 而认不出 `concat!(env!("CARGO_MANIFEST_DIR"), "…")`（基址与目标被拆到两行/两种
    // 拼接方式）——后者会落进"判不出目标"那一档，把计数从基线顶上去、让守卫红。
    // 这不是守卫的误报：**目标要能被机械判定**才有意义，换个写法让它看得见是正确做法
    // （实测：写成 `concat!` 时守卫报"基线 58 条 → 现在 59 条"）。
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/debug_session_vectors.json")
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "hex 串长度必须是偶数：{s}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("非法 hex"))
        .collect()
}

fn load() -> serde_json::Value {
    let text = std::fs::read_to_string(vectors_path()).unwrap_or_else(|e| {
        panic!(
            "读不到 {}：{e}\n（重新生成：cargo test -p forge-client --test debug_session_vectors 生成测试向量 -- --ignored）",
            vectors_path().display()
        )
    });
    serde_json::from_str(&text).expect("向量文件不是合法 JSON")
}

// ─────────────────────────────────────────────
// 生成器（不是断言）
// ─────────────────────────────────────────────

/// 重新生成向量文件。**只在有意改动协议字节时跑**，跑完必须逐条看 diff 确认改动的正是
/// 你打算改的那一处——这个文件的价值全部来自"没人会顺手刷新它"。
#[test]
#[ignore = "生成器；用 --ignored 显式跑"]
fn 生成测试向量() {
    let code = PairCode::parse(TEST_CODE).expect("测试码应当合法");
    let key = code.key();
    let sid = code.sid();
    let conn = ConnId::from_bytes(TEST_CONN);

    let verifier = to_hex(&derive_verifier(key, sid));
    let h2j = to_hex(&derive_conn_key(key, sid, &conn, Direction::HostToJoiner));
    let j2h = to_hex(&derive_conn_key(key, sid, &conn, Direction::JoinerToHost));

    // 密文向量：同一个明文、同一个 connId、计数器 0 与 1。
    let mut c = ConnCrypto::new(Role::Host, key, sid, &conn);
    let (c0, ct0) = c.send().seal(b"hello debug").expect("加密失败");
    let (c1, ct1) = c.send().seal(b"hello debug").expect("加密失败");
    assert_eq!((c0, c1), (0, 1));

    // 帧向量：每种类型各一帧。
    //
    // 🔴 **三种 JSON 载荷（Info / Exit / Error）的字段名必须钉在这里**——它们比字节型
    // 帧（Stdout/Stderr）更需要钉，理由见文件头那句"两端是两台可能不同版本的机器"：
    // 求助方与协助方**不是同一次发布的同一个进程**，`exitCode` 改成 `exit_code` 两端照样
    // 各自编译、各自单测全绿，只有混跑时才炸。（reviewer 2026-09-16 复核时点出：向量原来
    // 只冻了 5 种明帧，缺的正是这三个跨版本最相关的一侧。）
    let frames = [
        ("InfoRequest", Frame::InfoRequest.encode().unwrap()),
        (
            "ExecRequest",
            Frame::ExecRequest(forge_client::debug_session::frame::ExecRequest {
                command: "df -h".to_owned(),
                timeout_seconds: 60,
            })
            .encode()
            .unwrap(),
        ),
        ("Cancel", Frame::Cancel.encode().unwrap()),
        (
            "Info",
            Frame::Info(Box::new(InfoPayload {
                hostname: "dev-workstation-01".to_owned(),
                os: "Darwin 25.6.0 arm64".to_owned(),
                forge_version: "0.15.0".to_owned(),
                project_dir: "/Users/me/proj".to_owned(),
                shell: "/bin/zsh".to_owned(),
                path: "/usr/bin:/bin".to_owned(),
                daemon_pid: 4242,
                daemon_started_at_ms: 1_760_000_000_000,
                session_expires_at_ms: 1_760_003_600_000,
                network_diagnosis: "到 manager 可达".to_owned(),
            }))
            .encode()
            .unwrap(),
        ),
        ("Stdout", Frame::Stdout(b"out\n".to_vec()).encode().unwrap()),
        ("Stderr", Frame::Stderr(vec![0xff, 0x00]).encode().unwrap()),
        (
            "Exit",
            Frame::Exit(ExitPayload {
                exit_code: 7,
                signal: None,
                timed_out: false,
                truncated: true,
                duration_ms: 412,
            })
            .encode()
            .unwrap(),
        ),
        (
            "Error",
            Frame::Error(ErrorMessage { message: "并发已满".to_owned() }).encode().unwrap(),
        ),
    ];

    let doc = serde_json::json!({
        "_comment": [
            "debug_session 的固定测试向量。docs/design/36 §14。",
            "用途：把这些字节冻住，任何改动动了它们就让 tests/debug_session_vectors.rs 变红。",
            "重新生成：cargo test -p forge-client --test debug_session_vectors 生成测试向量 -- --ignored",
            "改完必须逐条看 git diff——这个文件的价值来自「没人会顺手刷新它」。",
        ],
        "cross_check": {
            "seed": "冻结当前实现产出的值。**不是**正确性的证明——见测试文件头的「诚实边界」。",
            "ciphertext": "已用独立实现交叉验证过（pycryptodome，与 Rust 侧无共享代码）。重跑：python3 crates/forge-client/tests/data/cross_check_chacha.py",
            "derivations": "**未经独立验证**：本机没有第二个 BLAKE3 实现（b3sum 未安装），这几组目前只是「冻结」，不是「被外部确认过」。",
        },
        "pair_code": {
            "code": TEST_CODE,
            "sid": sid,
            "key": key.as_str(),
            "note": "解析忽略大小写与连字符；I L O U 四个字母不在字母表里，出现即报错（不按 Crockford 别名接受）。",
        },
        "derivations": [{
            "conn_id": to_hex(&TEST_CONN),
            "verifier": verifier,
            "host_to_joiner": h2j,
            "joiner_to_host": j2h,
            "note": "verifier = derive_key(\"forge debug-session v1 join-verifier\", key ‖ sid)；两个连接密钥额外拌入 connId。",
        }],
        "sealed": [
            {"counter": c0, "plaintext_hex": to_hex(b"hello debug"), "ciphertext_hex": to_hex(&ct0)},
            {"counter": c1, "plaintext_hex": to_hex(b"hello debug"), "ciphertext_hex": to_hex(&ct1)},
        ],
        "frames": frames.iter().map(|(kind, bytes)| {
            serde_json::json!({"kind": kind, "bytes_hex": to_hex(bytes)})
        }).collect::<Vec<_>>(),
    });

    let mut text = serde_json::to_string_pretty(&doc).expect("序列化失败");
    text.push('\n');
    std::fs::create_dir_all(vectors_path().parent().expect("有父目录")).expect("建目录失败");
    std::fs::write(vectors_path(), text).expect("写向量文件失败");
    eprintln!("已写入 {}", vectors_path().display());
    // 顺手把 host 帧也打出来，方便人工对照（不进文件：它是"线上帧"，由 frame.rs 的单测覆盖）
    eprintln!(
        "host_frame(counter=0) = {}",
        to_hex(&encode_host_frame(&conn, c0, &ct0))
    );
}

// ─────────────────────────────────────────────
// 断言测试
// ─────────────────────────────────────────────

#[test]
fn 配对码向量与实现一致() {
    let v = load();
    let code = PairCode::parse(v["pair_code"]["code"].as_str().expect("缺 code"))
        .expect("向量里的码应当能解析");
    assert_eq!(code.sid(), v["pair_code"]["sid"].as_str().unwrap());
    assert_eq!(code.key().as_str(), v["pair_code"]["key"].as_str().unwrap());
    // 格式化回去必须得到同一个串（否则"生成"与"解析"其中一边漂了）
    assert_eq!(code.format(), v["pair_code"]["code"].as_str().unwrap());
}

#[test]
fn 派生向量与实现一致() {
    let v = load();
    let d = &v["derivations"][0];
    let code = PairCode::parse(TEST_CODE).expect("测试码应当合法");
    let key = code.key();
    let sid = code.sid();
    let mut id = [0u8; 16];
    id.copy_from_slice(&from_hex(d["conn_id"].as_str().unwrap()));
    let conn = ConnId::from_bytes(id);

    assert_eq!(
        to_hex(&derive_verifier(key, sid)),
        d["verifier"].as_str().unwrap(),
        "verifier 变了 —— 改动派生上下文/输入顺序会让新旧版本配不上对"
    );
    assert_eq!(
        to_hex(&derive_conn_key(key, sid, &conn, Direction::HostToJoiner)),
        d["host_to_joiner"].as_str().unwrap(),
        "host→joiner 连接密钥变了"
    );
    assert_eq!(
        to_hex(&derive_conn_key(key, sid, &conn, Direction::JoinerToHost)),
        d["joiner_to_host"].as_str().unwrap(),
        "joiner→host 连接密钥变了"
    );
}

#[test]
fn 密文向量与实现一致() {
    let v = load();
    let code = PairCode::parse(TEST_CODE).expect("测试码应当合法");
    let mut id = [0u8; 16];
    id.copy_from_slice(&from_hex(v["derivations"][0]["conn_id"].as_str().unwrap()));
    let mut c = ConnCrypto::new(Role::Host, code.key(), code.sid(), &ConnId::from_bytes(id));

    for item in v["sealed"].as_array().expect("sealed 应当是数组") {
        let counter = item["counter"].as_u64().unwrap();
        let plaintext = from_hex(item["plaintext_hex"].as_str().unwrap());
        let (got_counter, got_ct) = c.send().seal(&plaintext).expect("加密失败");
        assert_eq!(got_counter, counter, "计数器起点变了");
        assert_eq!(
            to_hex(&got_ct),
            item["ciphertext_hex"].as_str().unwrap(),
            "计数器 {counter} 上的密文变了 —— nonce 布局、AAD 或算法被动过"
        );
    }
}

#[test]
fn 帧编码向量与实现一致() {
    let v = load();
    for item in v["frames"].as_array().expect("frames 应当是数组") {
        let kind = item["kind"].as_str().unwrap();
        let expected = from_hex(item["bytes_hex"].as_str().unwrap());
        let frame = match kind {
            "InfoRequest" => Frame::InfoRequest,
            "ExecRequest" => Frame::ExecRequest(forge_client::debug_session::frame::ExecRequest {
                command: "df -h".to_owned(),
                timeout_seconds: 60,
            }),
            "Cancel" => Frame::Cancel,
            "Info" => Frame::Info(Box::new(InfoPayload {
                hostname: "dev-workstation-01".to_owned(),
                os: "Darwin 25.6.0 arm64".to_owned(),
                forge_version: "0.15.0".to_owned(),
                project_dir: "/Users/me/proj".to_owned(),
                shell: "/bin/zsh".to_owned(),
                path: "/usr/bin:/bin".to_owned(),
                daemon_pid: 4242,
                daemon_started_at_ms: 1_760_000_000_000,
                session_expires_at_ms: 1_760_003_600_000,
                network_diagnosis: "到 manager 可达".to_owned(),
            })),
            "Stdout" => Frame::Stdout(b"out\n".to_vec()),
            "Stderr" => Frame::Stderr(vec![0xff, 0x00]),
            "Exit" => Frame::Exit(ExitPayload {
                exit_code: 7,
                signal: None,
                timed_out: false,
                truncated: true,
                duration_ms: 412,
            }),
            "Error" => Frame::Error(ErrorMessage { message: "并发已满".to_owned() }),
            other => panic!("向量里出现了测试没覆盖的帧类型 {other}"),
        };
        assert_eq!(
            frame.encode().expect("编码失败"),
            expected,
            "帧类型字节 {kind} 的编码变了 —— 类型字节是协议的一部分"
        );
        // 反向也要成立（解码回同一帧）
        assert_eq!(Frame::decode(&expected).expect("解码失败"), frame, "{kind}");
    }
}

/// 向量文件里记的每一个帧类型，都必须被上面那条测试覆盖到。
///
/// ⚠️ **它实际能防的是"向量的条目被人删掉/改名"，不是"加了新帧类型忘了补断言"**
/// （reviewer 2026-09-16 复核时指出原注释把这两件事混成一件）。判据很直接：它比对的是
/// **硬编码的列表**，所以真加了第 9 种帧而没动这个列表，它不会红。**真正挡住"新帧类型
/// 没有编码实现"的是 `Frame::encode` 的穷尽 match**（那是编译期防线，比这条强一档）。
/// 这条守着的是另一半：有人把向量文件里 Info/Exit/Error 那几条手工删了（或改了 `kind`
/// 字面量），而被删的那几条恰恰是跨版本最相关的三个——那种改动不会有任何别的东西报错。
#[test]
fn 向量覆盖了所有帧类型() {
    let v = load();
    let kinds: Vec<&str> = v["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect();
    // §8 的八种明帧，一个都不能少
    for expected in [
        "InfoRequest",
        "ExecRequest",
        "Cancel",
        "Info",
        "Stdout",
        "Stderr",
        "Exit",
        "Error",
    ] {
        assert!(
            kinds.contains(&expected),
            "向量里缺 {expected}；kinds = {kinds:?}"
        );
    }
    assert_eq!(kinds.len(), 8, "向量里的帧条目数应当恰好等于 §8 的帧类型数：{kinds:?}");
}
