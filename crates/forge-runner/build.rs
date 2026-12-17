//! forge-runner build.rs —— 把「这个二进制是从哪个版本/哪个 commit 编出来的」嵌进产物。
//!
//! 🔴 **本文件与 `crates/forge-client/build.rs` 是逐字相同的两份副本，改一份必须同步另一份。**
//! 没有抽成共享 crate 是有意的（一个 build-dependency crate 换来 62 行去重，不划算），
//! 但**两份不一致时不会有任何东西报错**——所以这行指路必须留着。
//! （2026-09-04：runner 侧补上。在此之前 `forge-runner --version` **恒等于 `0.1.0`**，
//! 见下面那段"为什么不直接用 CARGO_PKG_VERSION"——那正是 runner 当时的实际状态。）
//!
//! 【为什么需要它】2026-08-26 之前,**没有任何办法查出一台机器在跑哪个版本的 forge**
//! （fast-follow §㉝）:CLI 没有 `--version`、client 不向 manager 上报版本、manager 也没有
//! 「client 版本」这个概念。直接后果是三台开发机上散着 7 份以上 forge 副本、名字各不相同,
//! 而**你不能问一个二进制它是谁**——只能拿 sha256 去比对一份没人维护的记录。
//!
//! 【为什么不直接用 `CARGO_PKG_VERSION`】因为它是错的。workspace 的 `version = "0.1.0"`
//! 从建仓起就没动过,而发布 tag 已经到了 `v0.7.1`。`#[command(version)]` 默认取
//! `CARGO_PKG_VERSION`,那样 `forge --version` 会**信心十足地报一个错版本号**——
//! 比没有版本号更糟:没有的时候人知道去查,报错的时候人会信。
//!
//! 【真相源是 git tag,不是 Cargo.toml】tag 才是发布身份。所以这里按可靠性排序取三处:
//!   1. `CI_COMMIT_TAG` —— CI 在 tag 流水线上必然有,且**不受浅克隆影响**（GitLab 默认
//!      `GIT_DEPTH=20`,浅克隆可能拿不到 tag 对象,`git describe` 会失败）。
//!   2. `git describe --tags --always --dirty` —— 本地开发时用。发布点之后的提交会得到
//!      `v0.7.1-3-g27a08d4` 这种,工作区脏还会带 `-dirty`,**手工编的二进制因此一眼可辨**。
//!   3. 都拿不到时退回 `CARGO_PKG_VERSION` 并**显式标 `-unknown`**——宁可承认不知道,
//!      也不要报一个看起来像正式版本号的假值。
//!
//! 取不到 git 信息**不是错误**,不 panic、不 fail build:源码 tarball、无 git 的构建环境
//! 都是合法场景,只是那时版本信息降级而已。
//!
//! 【macOS 下额外做一件事：把 `macos/Info.plist` 嵌进产物】见本文件末尾那段 `if`。
//! 原因：macOS 15+ 的本地网络隐私（LNP）只对**能弹出授权框**的程序弹窗，而**没有内嵌 plist
//! 的裸 Mach-O 弹不出窗、被直接静默拒绝（errno 65）、且不报任何错**——既不失败构建也不变红，
//! 只在用户机器上才露馅。完整证据与方案见 `docs/design/37-LNP授权落地实施计划.md`，
//! 机制部分见 `docs/design/35-macOS本地网络权限自主管理方案.md` §1（F4/F6/F12）。
//! ⚠️ 那段**只对 `target_os = "macos"` 生效**，其余平台一个字节都不变。
//! ⚠️ runner 今天多半用不上它（root LaunchDaemon 在第 1 层就被放行），但**不要因为"用不上"删掉**：
//! 非 root `UserName` 形态的 LaunchDaemon 会被拦，而形态是会变的——理由见 docs/design/37 §3.2。

use std::process::Command;

fn main() {
    // HEAD 变了要重新生成（切分支/新提交都会动这两个文件之一）。拿不到就算了——
    // 最坏情况是版本串停留在上次构建的值,不值得为此让构建失败。
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs");
    println!("cargo:rerun-if-env-changed=CI_COMMIT_TAG");

    println!("cargo:rustc-env=FORGE_VERSION={}", resolve_version());

    // macOS：把 `macos/Info.plist` 链进产物（`__TEXT,__info_plist` 段）。
    //
    // 唯一作用是让这个二进制具备 LNP 的【弹窗资格】——没有它弹不出窗、被静默拒绝（errno 65）
    // 且不报任何错。**这不是可选的美化**：`CFBundleIdentifier` 必须与 CI `codesign --identifier`
    // 的值逐字相同（LNP 的持久记录键 = (可执行文件路径, 签名标识)）。
    // ⚠️ 这里**不**决定弹窗里显示的名字——那取的是可执行文件名，改 CFBundleName 不会生效。
    //
    // 只作用于 bin target（`-bins`）；测试二进制不带 plist，而测试本来就在终端上下文里跑，不受影响。
    // plist 文件缺失时 `-sectcreate` 会在链接期报错——那是响亮的失败，符合预期。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let plist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("macos/Info.plist");
        println!("cargo:rerun-if-changed={}", plist.display());
        println!("cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}", plist.display());
    }
}

fn resolve_version() -> String {
    // 1. CI 的 tag 流水线——最可靠,且不受浅克隆影响。
    if let Ok(tag) = std::env::var("CI_COMMIT_TAG")
        && !tag.trim().is_empty()
    {
        return tag.trim().to_string();
    }

    // 2. 本地 git。`--always` 保证没有 tag 时也能回退到裸 sha,`--dirty` 让"工作区有未提交
    //    改动时编出来的二进制"自报家门——那正是最容易混进机器、又最难追溯的一类产物。
    if let Some(desc) = git(&["describe", "--tags", "--always", "--dirty"]) {
        return desc;
    }

    // 3. 都没有。**显式标注不知道**,不要让 0.1.0 这个从没维护过的值冒充正式版本号。
    format!("{}-unknown", env!("CARGO_PKG_VERSION"))
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}
