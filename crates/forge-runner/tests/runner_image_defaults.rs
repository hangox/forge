//! 生产 runner 镜像必须**自带** `RUST_LOG=info` 默认值，且必须落在**最终阶段**。
//!
//! 【为什么这条值得一条测试】`crates/forge-runner/src/main.rs` 只有一层
//! `EnvFilter::from_default_env()`——不设 `RUST_LOG` 时它只放行 `ERROR`。对生产 docker
//! runner 来说，这意味着「容器正常 Up、心跳正常、构建照常成败，但 `docker logs` 里几乎
//! 什么都看不到」，而那个"什么都看不到"与"这台机器本来就没出事"**完全同形**。
//! 2026-09-30 核查：五台 docker runner 都靠 `docker run -e RUST_LOG=info` 带上它，
//! **镜像里没有兜底**——于是"照 `docker inspect` 快照派生 `docker run` 参数时漏掉一个
//! flag"就等于把那台的 INFO/WARN 静默关掉（见 `.claude/skills/forge-deploy` 目标 B
//! 那两段"派生参数模板坑"，漏项是已经真实发生过的事故形态）。
//!
//! 【为什么不测"集成测试仍能覆盖"】那件事由 compose 的 `environment:` 保证（Docker 的
//! `docker run -e` / compose `environment:` 优先级高于镜像 `ENV`），是本测试够不到的
//! 运行时语义，只写在 Dockerfile 与 compose 的注释里，不在这里假装测过。
//!
//! 【判据自查（§㊸：有没有一个更笨的实现也能通过？）】有：`text.contains("RUST_LOG=info")`
//! ——它**照样能过**，哪怕那行 `ENV` 写在 builder 阶段里。而写在 builder 阶段的 `ENV`
//! **根本不会出现在最终镜像里**：镜像构建会成功、CI 会绿、部署也照常，
//! 只有"这台 runner 的 `docker logs` 还是那么安静"这一个症状，且它与"没改"同形。
//! ⇒ 所以下面**按阶段切分**，只认最后那个 `FROM` 之后的 `ENV`——这条测试的全部价值
//! 就在这一点上，不是"有没有这行字"。

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    // 🔴 **写成一行、并用字面量 `join("../..")`，不要"整理"成 `.parent().and_then(..)`。**
    //
    // `scripts/ci` 的 `repo-read-refs` 守卫是**逐行**扫"读仓库文件"的引用：只有"同一行里既有
    // `CARGO_MANIFEST_DIR`、又有指向字面量的 `join(...)`"这种形态它才判得出所以然。写成
    // `PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().and_then(|p| p.parent())` 会落进
    // 它"判不知道读的是哪个路径"那一档，把那个计数从基线顶上去 —— **CI 上就是这么红的**
    // （实测 `guards.test.ts`：71 条 → 72 条）。这不是守卫误报：**目标要能被机械判定**
    // 才有意义，换个写法让它看得见才是正确做法（同款先例见
    // `crates/forge-client/src/ide/events.rs` 里往上退两级的那句）。
    //
    // `../..` 从 `crates/forge-runner` 正好退到仓库根；守卫把"解析到仓库根"识别为**基址**
    // 而不是"读某个具体文件"，按它既有的设计跳过（不是豁免、也没进基线）。
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读 {} 失败: {e}", path.display()))
}

/// 把 Dockerfile 拆成「每个 stage 的指令列表」。
///
/// 只实现本测试需要的两条 Dockerfile 词法规则（刻意不引第三方 parser）：
/// 1. **续行**：以 `\` 结尾的逻辑行要拼起来——`RUN apt-get install \` 那种写法在
///    运行时阶段比比皆是，不拼的话后续指令会被误当成新指令。
/// 2. **注释**：只认整行注释（首个非空白字符是 `#`）。Dockerfile 里行内的 `#` 不是注释，
///    按注释切会误伤 `ENV X=a#b` 这类值。
fn stages(text: &str) -> Vec<Vec<String>> {
    let mut logical: Vec<String> = Vec::new();
    let mut pending = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim_end();
        if pending.is_empty() && trimmed.trim_start().starts_with('#') {
            continue; // 整行注释
        }
        if let Some(head) = trimmed.strip_suffix('\\') {
            pending.push_str(head);
            continue;
        }
        pending.push_str(trimmed);
        logical.push(std::mem::take(&mut pending));
    }
    if !pending.is_empty() {
        logical.push(pending);
    }

    let mut out: Vec<Vec<String>> = Vec::new();
    for line in logical {
        if line.trim().is_empty() {
            continue;
        }
        if line.to_ascii_uppercase().starts_with("FROM ") {
            out.push(Vec::new());
        }
        // 出现在第一个 FROM 之前的指令（`ARG RUST_BASE=...` 那一批）不属于任何 stage，
        // 丢弃——它们本来就不作用于最终镜像。
        if let Some(stage) = out.last_mut() {
            stage.push(line);
        }
    }
    out
}

/// 取某个 stage 里所有 `ENV` 指令中出现过的 `<key>=<value>`（一个 `ENV` 可以带多对）。
fn env_pairs(instructions: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for ins in instructions {
        let trimmed = ins.trim();
        if !trimmed.to_ascii_uppercase().starts_with("ENV ") {
            continue;
        }
        let rest = trimmed[4..].trim();
        // 两种合法形态：`ENV k=v k2=v2`（现代）与 `ENV k v`（旧式）。这里只需要前者，
        // 后者没有 `=`，直接被下面的 split 跳过——旧式在这份 Dockerfile 里没有用到。
        for token in rest.split_whitespace() {
            if let Some((k, v)) = token.split_once('=') {
                out.push((k.to_string(), v.trim_matches('"').to_string()));
            }
        }
    }
    out
}

const DOCKERFILE: &str = "tests/integration/images/forge-runner/Dockerfile";

#[test]
fn final_image_stage_defaults_rust_log_to_info() {
    let text = read(DOCKERFILE);
    let stages = stages(&text);

    // 先证明"最后阶段"是个有意义的概念——只有一个 stage 的 Dockerfile 上，这条测试
    // 退化成 `contains`，就失去了它存在的理由（那份文件同时是生产镜像，见其文件头）。
    assert!(
        stages.len() >= 2,
        "{DOCKERFILE} 应当是多阶段构建（builder + dockercli + runtime），实际只有 {} 个 stage；\
         单阶段时下面的『最终阶段』断言不再比 `contains` 更强，这条测试也就没有意义了",
        stages.len()
    );

    let runtime = stages.last().expect("至少一个 stage");

    // 运行时阶段必须还有 ENTRYPOINT——顺带钉住"改 ENV 时没有把启动入口一起改坏"。
    assert!(
        runtime.iter().any(|i| i.trim().to_ascii_uppercase().starts_with("ENTRYPOINT")),
        "最终阶段应当保留 ENTRYPOINT；实际指令：{runtime:#?}"
    );

    let pairs = env_pairs(runtime);
    let assignments: Vec<&(String, String)> = pairs.iter().filter(|(k, _)| k == "RUST_LOG").collect();

    assert!(
        !assignments.is_empty(),
        "最终阶段没有 `ENV RUST_LOG=...`。不设它时 main.rs 的 `EnvFilter::from_default_env()` \
         只放行 ERROR ⇒ 这台 docker runner 的 INFO/WARN 会静默消失，而症状与『本来就没出事』同形。\
         实际 ENV：{:?}",
        pairs
    );

    // 最后一个赋值才是生效值（Dockerfile 里后写的 ENV 覆盖先写的）。
    let (_, last_value) = assignments.last().expect("已断言非空");
    assert_eq!(
        last_value, "info",
        "最终阶段最后一个 `RUST_LOG` 赋值必须是 `info`（实际 {last_value:?}）。\
         这条只约束**镜像默认值**：`docker run -e RUST_LOG=...` / compose 的 `environment:` \
         优先级更高，运行时覆盖不受影响（集成测试就依赖这一点把级别调成 debug）。"
    );
}

#[test]
fn final_image_stage_defaults_docker_config_to_srv_forge_dot_docker() {
    let text = read(DOCKERFILE);
    let stages = stages(&text);
    assert!(stages.len() >= 2, "{DOCKERFILE} 应当是多阶段构建，实际 {} 个 stage", stages.len());

    let runtime = stages.last().expect("至少一个 stage");
    let pairs = env_pairs(runtime);
    let assignments: Vec<&(String, String)> = pairs.iter().filter(|(k, _)| k == "DOCKER_CONFIG").collect();

    assert!(
        !assignments.is_empty(),
        "最终阶段没有 `ENV DOCKER_CONFIG=...`。部分宿主机（如 HOME=/ 的 runner-linux-1/2/3）\
         不设置它会把 Docker 凭据读向容器可写层 `/.docker`，重建即丢。\
         实际 ENV：{:?}",
        pairs
    );

    let (_, last_value) = assignments.last().expect("已断言非空");
    assert_eq!(
        last_value, "/srv/forge/.docker",
        "最终阶段最后一个 `DOCKER_CONFIG` 赋值必须是 `/srv/forge/.docker`（实际 {last_value:?}）。\
         运行时仍可通过 `-e DOCKER_CONFIG=...` 覆盖。"
    );
}

/// 反证（正对照）：把上面那条测试的"阶段感知"去掉会发生什么，用一个**构造出来的**样本
/// 直接演示——`ENV` 写在 builder 阶段时，逐字节 `contains` 为真、但最终镜像里并没有它。
///
/// 这条不读仓库文件，测的是上面 `stages`/`env_pairs` 这两个 helper 的语义本身：
/// 如果哪天有人把 `stages` 改成"不切分、整份文件一个 stage"，本用例会变红，
/// 从而说明"最后阶段"这个断言在那之前一直是有效的。
#[test]
fn stage_split_is_what_makes_the_final_stage_assertion_meaningful() {
    let sample = "\
FROM alpine AS builder
ENV RUST_LOG=info
RUN echo builder

FROM alpine AS runtime
ENTRYPOINT [\"/bin/sh\"]
";
    let stages = stages(sample);
    assert_eq!(stages.len(), 2, "样本应当被切成两个 stage");

    let builder = &stages[0];
    let runtime = &stages[1];

    // 这就是那条更笨的实现会踩的坑：整份文件 contains 为真，但它作用不到最终镜像。
    assert!(
        sample.contains("RUST_LOG=info"),
        "样本前提：整份文件里确实有这行字"
    );
    assert!(
        env_pairs(builder).iter().any(|(k, _)| k == "RUST_LOG"),
        "样本前提：这行 ENV 落在 builder 阶段"
    );

    let runtime_assignments: Vec<_> = env_pairs(runtime).into_iter().filter(|(k, _)| k == "RUST_LOG").collect();
    assert!(
        runtime_assignments.is_empty(),
        "最终阶段不该拿到 builder 阶段的 ENV——`ENV` 不跨 stage 传播，这正是上面那条测试\
         必须按阶段切分、不能只 `contains` 的原因"
    );
}
