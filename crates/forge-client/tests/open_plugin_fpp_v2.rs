//! 48 号 Phase 2 开放插件扩展体系（FPP v2）端到端与反证集成测试（P2-1 / P2-4 / P2-5 / P2-6）。
//!
//! - `P2-1`：使用本仓真实编译的 `forge-plugin-git` 二进制，验证 `manifest` `exit 2` 自动降级 FPP v1、
//!   缓存入 `meta.json`（`detectedProtocol = 1`）、二次运行命中缓存不重探、`shim.collect` 产出合法 `git` 快照；
//! - `P2-4`：`artifact.process` CoW 隔离核、`HookSpec` `action`/互斥校验、`stderr` 实时流式透传（NDJSON `LogEvent`）、
//!   `deliverables` 路径逃逸与 SHA-256 守卫、`result/deliverables.json` 原子落盘；
//! - `P2-5`：凭据环境变量遮蔽（`FORGE_TOKEN`/`FORGE_JOB_SECRET`/`fgp_*`/`fgr_*`）、`PluginConfigEntry` 宿主保留键隔离、
//!   `source = "workspace"` 路径逃逸拦截、`FORGE_PLUGIN_PATH` 覆盖与 `ReportMeta.pluginOverride = true`、
//!   以及 `main.rs` 防误提交红线；
//! - `P2-6`：使用旧版 `v0.29.2` 二进制（优先 `FORGE_V0_29_2_BIN`，否则默认探测 `~/.local/bin/forge`）验证双分支安全过渡（0 误构）。

use std::collections::BTreeMap;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::Path as AxumPath;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use flate2::{Compression, write::GzEncoder};
use forge_client::config::project::{PluginConfigEntry, PluginSource, ProjectConfig};
use forge_client::plugins::{
    PluginProtocol, collect_enabled_plugins_with_cache, load_enabled_plugins_with_cache,
};
use forge_proto::data_plane::{
    CapabilityLimits, ClientControlFrame, DataOperation, RunnerControlFrame,
};
use forge_proto::framing::{read_json_frame, write_json_frame};
use iroh::endpoint::presets;
use iroh::{Endpoint, RelayMap, RelayMode, SecretKey};
use iroh_relay::server::{RelayConfig, Server as RelayServer, ServerConfig};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let i = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "forge-client-open-plugin-{tag}-{}-{i}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

fn forge_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_forge"))
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn find_real_forge_plugin_git_binary() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "forge-plugin-git.exe"
    } else {
        "forge-plugin-git"
    };
    let collect_candidates = || {
        let mut candidates = Vec::new();
        if let Some(dir) = forge_bin().parent() {
            candidates.push(dir.join(exe_name));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join(exe_name));
            }
        }
        candidates.push(repo_root().join("target/debug").join(exe_name));
        candidates
    };
    if let Some(found) = collect_candidates().into_iter().find(|p| p.is_file()) {
        return found;
    }

    let cargo = option_env!("CARGO").unwrap_or("cargo");
    let mut cmd = Command::new(cargo);
    cmd.current_dir(repo_root())
        .args(["build", "-p", "forge-plugin-git", "--bin", "forge-plugin-git"]);
    if std::env::var_os("CARGO_TARGET_DIR").is_none()
        && let Some(dir) = forge_bin().parent()
        && let Some(target_root) = dir.parent()
    {
        cmd.arg("--target-dir").arg(target_root);
    }
    let build = cmd.output().expect("触发按需编译 forge-plugin-git 失败");
    assert!(
        build.status.success(),
        "按需编译 `{exe_name}` 失败 (exit={:?}):\nstdout: {}\nstderr: {}",
        build.status.code(),
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    collect_candidates()
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| {
            panic!(
                "已执行 `cargo build -p forge-plugin-git --bin forge-plugin-git`，仍未找到 `{exe_name}`"
            )
        })
}

async fn spawn_http(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

// ── P2-1：存量 FPP v1 兼容（真实 forge-plugin-git 二进制）───────────────────────

fn current_release_platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-arm64",
        ("macos", "x86_64") => "macos-x86_64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("windows", "x86_64") => "windows-x86_64",
        other => panic!("unsupported test platform: {other:?}"),
    }
}

#[tokio::test]
async fn p2_1_real_forge_plugin_git_binary_degrades_to_fpp_v1_caches_in_meta_json_and_collects_shims() {
    let real_bin = find_real_forge_plugin_git_binary();
    let raw_bin = std::fs::read(&real_bin).expect("读取真实 forge-plugin-git 二进制失败");
    let gz = gzip_bytes(&raw_bin);
    let gz_sha = sha256_hex(&gz);
    let platform = current_release_platform().to_string();

    let gz_dl = gz.clone();
    let sha_meta = gz_sha.clone();
    let sha_dl = gz_sha.clone();
    let plat_meta = platform.clone();

    let app = Router::new()
        .route(
            "/v1/plugins/git/latest",
            get(move || {
                let sha = sha_meta.clone();
                let plat = plat_meta.clone();
                let size = gz.len();
                async move {
                    Json(json!({
                        "name": "git",
                        "version": "0.1.0",
                        "state": "published",
                        "assets": [{ "platform": plat, "sha256": sha, "sizeBytes": size }]
                    }))
                }
            }),
        )
        .route(
            "/v1/plugins/git/releases/0.1.0/download/{platform}",
            get(move || {
                let body = gz_dl.clone();
                let sha = sha_dl.clone();
                async move {
                    let mut headers = HeaderMap::new();
                    headers.insert("x-forge-plugin-name", HeaderValue::from_static("git"));
                    headers.insert("x-forge-plugin-version", HeaderValue::from_static("0.1.0"));
                    headers.insert(
                        "x-forge-plugin-sha256",
                        HeaderValue::from_str(&sha).unwrap(),
                    );
                    (headers, body)
                }
            }),
        );
    let (mgr_url, srv) = spawn_http(app).await;

    let tmp = temp_dir("p2-1-real-git-plugin");
    let cache_base = tmp.join("cache-plugins");
    let proj_root = tmp.join("git-proj");
    std::fs::create_dir_all(&proj_root).unwrap();

    // 初始化真实 git 仓以验证 forge-plugin-git 的 shim.collect 真实产出
    assert!(Command::new("git").args(["init"]).current_dir(&proj_root).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.email", "p2@example.com"]).current_dir(&proj_root).status().unwrap().success());
    assert!(Command::new("git").args(["config", "user.name", "p2"]).current_dir(&proj_root).status().unwrap().success());
    std::fs::write(proj_root.join("README.md"), "hello\n").unwrap();
    assert!(Command::new("git").args(["add", "."]).current_dir(&proj_root).status().unwrap().success());
    assert!(Command::new("git").args(["commit", "-m", "init"]).current_dir(&proj_root).status().unwrap().success());

    let mut plugins = BTreeMap::new();
    plugins.insert(
        "git".to_string(),
        PluginConfigEntry {
            enabled: true,
            version: None,
            source: PluginSource::Manager,
            command: None,
            options: BTreeMap::new(),
        },
    );
    let project = ProjectConfig {
        min_forge_version: None,
        name: "demo".to_string(),
        manager_url: Some(mgr_url),
        token: Some("fgp_test".to_string()),
        zero_config: false,
        images: Default::default(),
        sync: Default::default(),
        cache: Vec::new(),
        run: Default::default(),
        relay: Default::default(),
        tags: Vec::new(),
        tasks: Default::default(),
        hooks: Vec::new(),
        plugins,
        sync_engine: None,
    };

    // 1. 首次加载：下载真实 forge-plugin-git，manifest 返回 exit 2 自动降级为 FPP v1 并落盘 meta.json
    let first = load_enabled_plugins_with_cache(&proj_root, &project, &cache_base, "v0.30.0", false)
        .await
        .expect("真实 forge-plugin-git 应自动降级为 FPP v1");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].protocol, PluginProtocol::V1);
    assert!(!first[0].from_cache, "首次探测应实时运行 manifest 握手");

    let meta_path = cache_base.join("git/0.1.0/meta.json");
    let meta_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(
        meta_json["detectedProtocol"], 1,
        "降级 FPP v1 结果必须缓存进 meta.json: {meta_json}"
    );

    // 2. 二次加载：直接从 meta.json 命中缓存，不重复探测
    let second = load_enabled_plugins_with_cache(&proj_root, &project, &cache_base, "v0.30.0", false)
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].protocol, PluginProtocol::V1);
    assert!(second[0].from_cache, "二次加载必须命中 meta.json 缓存，不重复执行 manifest 探测");

    // 3. 执行 shim.collect：真实产出与 47 号完全一致的 git CommandShimSnapshot
    let rt = collect_enabled_plugins_with_cache(
        &proj_root,
        &project,
        &cache_base,
        "v0.30.0",
        None,
        None,
        None,
    )
    .await
    .unwrap()
    .expect("真实 git 仓应采集到 git shim 快照");
    assert!(rt.active);
    assert_eq!(rt.shims.len(), 1);
    assert_eq!(rt.shims[0].command, "git");
    assert!(
        rt.shims[0]
            .entries
            .iter()
            .any(|e| e.argv == vec!["rev-parse".to_string(), "HEAD".to_string()] && e.exit_code == 0),
        "应包含真实 rev-parse HEAD 快照: {:?}",
        rt.shims[0].entries
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

// ── P2-4：artifact.process 隔离、action 校验、stderr 流式透传与 deliverables 守卫 ──

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p2_4_artifact_process_isolation_action_validation_streaming_stderr_and_deliverables_guard() {
    let payload = b"raw-artifact-bytes-must-stay-immutable".to_vec();
    let payload_sha = sha256_hex(&payload);
    let payload_len = payload.len();
    let payload_for_dl = payload.clone();
    let sha_for_snap = payload_sha.clone();

    let runner_url_cell = Arc::new(std::sync::Mutex::new(String::new()));
    let url_for_snap = runner_url_cell.clone();

    let app = Router::new()
        .route(
            "/v1/builds/{id}",
            get(move |AxumPath(job_id): AxumPath<String>| {
                let sha = sha_for_snap.clone();
                let rurl = url_for_snap.lock().unwrap().clone();
                async move {
                    Json(json!({
                        "jobId": job_id,
                        "project": "demo",
                        "command": ["true"],
                        "artifacts": [{
                            "index": 0,
                            "name": "bundle.bin",
                            "relativePath": "out/bundle.bin",
                            "size": payload_len,
                            "sha256": sha,
                            "downloadUrl": format!("/v1/jobs/{job_id}/artifacts/0"),
                        }],
                        "status": "succeeded",
                        "timeline": { "createdAt": 1, "promotedAt": 2, "readyAt": 3, "assignedAt": 4, "startedAt": 5, "finishedAt": 6 },
                        "jobSecret": "sec_1",
                        "runner": { "id": "run_1", "name": "mock", "httpUrl": rurl },
                        "workspaceQueuePosition": null,
                        "runnerQueuePosition": null,
                        "etaSeconds": null,
                        "uncertainSince": null,
                        "syncStats": null,
                        "allocationStats": null,
                        "executionStats": null,
                        "error": null,
                        "errorCode": null,
                        "jobSecretExpiresAt": null,
                    }))
                }
            }),
        )
        .route(
            "/v1/jobs/{id}/artifacts/0",
            get(move || {
                let body = payload_for_dl.clone();
                async move { body }
            }),
        )
        .route(
            "/v1/builds/{id}/pull-observations",
            post(|| async { Json(json!({ "ok": true })) }),
        );
    let (mgr_url, srv) = spawn_http(app).await;
    *runner_url_cell.lock().unwrap() = mgr_url.clone();

    let tmp = temp_dir("p2-4-artifact-process");
    let home = tmp.join("home");
    let proj = tmp.join("proj");
    std::fs::create_dir_all(home.join(".forge")).unwrap();
    std::fs::write(home.join(".forge/config.toml"), "[network]\nmode = \"http-only\"\n").unwrap();
    std::fs::create_dir_all(proj.join(".forge/plugins/art-plug")).unwrap();

    // 真实 FPP v2 插件：支持 ok-pack / escape-pack / bad-sha 三种 action
    std::fs::write(
        proj.join(".forge/plugins/art-plug/plugin.cjs"),
        r#"#!/usr/bin/env node
const fs = require("fs");
const path = require("path");

const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({
    protocolVersion: 2,
    name: "art-plug",
    version: "0.1.0",
    capabilities: ["artifact.process"],
    actions: ["ok-pack", "escape-pack", "bad-sha"],
    optionsSchema: {
      type: "object",
      additionalProperties: false,
      required: ["label"],
      properties: { label: { type: "string" } }
    },
    tools: []
  }));
  process.exit(0);
}

if (cmd === "invoke" && process.argv[3] === "artifact.process") {
  const req = JSON.parse(fs.readFileSync(0, "utf8"));
  const action = req.action;
  const resultDir = req.resultDir;
  const workArt = req.artifacts[0].path;
  // 故意篡改 work/ 里的输入文件，验证 raw/ 绝对不受影响
  fs.writeFileSync(workArt, Buffer.from("MUTATED-IN-WORK-COPY"));
  console.error("step-progress: mutating work copy and packaging");

  if (action === "ok-pack") {
    const out = path.join(resultDir, "final.pkg");
    fs.writeFileSync(out, Buffer.from(`delivered:${req.options.label}`));
    console.log(JSON.stringify({
      summary: "packaged ok",
      deliverables: [{
        id: "main-pkg",
        kind: "pkg",
        relativePath: "final.pkg",
        metadata: { label: req.options.label }
      }]
    }));
    process.exit(0);
  }
  if (action === "escape-pack") {
    // 故意写出一个 resultDir 外部文件并试图用 ../ 逃逸
    const outside = path.join(path.dirname(path.dirname(resultDir)), "escape.ipa");
    fs.writeFileSync(outside, Buffer.from("ESCAPE"));
    console.log(JSON.stringify({
      deliverables: [{
        id: "evil",
        kind: "ipa",
        relativePath: "../../escape.ipa"
      }]
    }));
    process.exit(0);
  }
  if (action === "bad-sha") {
    const out = path.join(resultDir, "final.pkg");
    fs.writeFileSync(out, Buffer.from("real-bytes"));
    console.log(JSON.stringify({
      deliverables: [{
        id: "bad",
        kind: "pkg",
        relativePath: "final.pkg",
        sha256: "0".repeat(64)
      }]
    }));
    process.exit(0);
  }
}
process.exit(2);
"#,
    )
    .unwrap();

    std::fs::write(
        proj.join(".forge/config.toml"),
        format!(
            r#"
name = "demo"
manager_url = "{mgr_url}"
token = "fgp_test"

[plugins.art-plug]
enabled = true
source = "workspace"
command = ["node", ".forge/plugins/art-plug/plugin.cjs"]
label = "prod-v1"

[tasks.good]
script = [["true"]]
[[tasks.good.hooks]]
on = "client"
phase = "after"
plugin = "art-plug"
action = "ok-pack"

[tasks.bad-action]
script = [["true"]]
[[tasks.bad-action.hooks]]
on = "client"
phase = "after"
plugin = "art-plug"
action = "typo-action"

[tasks.escape]
script = [["true"]]
[[tasks.escape.hooks]]
on = "client"
phase = "after"
plugin = "art-plug"
action = "escape-pack"

[tasks.bad-sha]
script = [["true"]]
[[tasks.bad-sha.hooks]]
on = "client"
phase = "after"
plugin = "art-plug"
action = "bad-sha"
"#
        ),
    )
    .unwrap();

    // 1. 拼错 action 在 --dry-run 离线拒绝（退出码 2）
    let bad_act = Command::new(forge_bin())
        .args(["run", "--task", "bad-action", "--dry-run"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(bad_act.status.code(), Some(2), "拼错 action 必须在 --dry-run 退出 2");
    assert!(
        String::from_utf8_lossy(&bad_act.stderr).contains("typo-action"),
        "{}",
        String::from_utf8_lossy(&bad_act.stderr)
    );

    // 2. 正常 artifact.process：work/ 篡改不改 raw/ + stderr 实时转 NDJSON LogEvent + deliverables.json 补算真实 sha256
    let ok_pull = Command::new(forge_bin())
        .args(["pull", "--task", "good", "--output", "ndjson", "job_p2_4_ok"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(
        ok_pull.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok_pull.stdout),
        String::from_utf8_lossy(&ok_pull.stderr)
    );

    // 校验 NDJSON 中包含按行透传的客户端 stderr LogEvent
    let ndjson_events: Vec<Value> = String::from_utf8_lossy(&ok_pull.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    assert!(
        ndjson_events.iter().any(|ev| {
            ev["event"] == "log"
                && ev["source"] == "client"
                && ev["stream"] == "stderr"
                && ev["line"]
                    .as_str()
                    .is_some_and(|s| s.contains("[plugin:art-plug]") && s.contains("step-progress"))
        }),
        "机器模式必须把插件 stderr 按行封装为 LogEvent: {ndjson_events:?}"
    );

    // 校验 raw/ 字节 SHA-256 保持原样（work/ 被插件改写不污染 raw/）
    let job_dir = proj.join(".forge/local-actions/job_p2_4_ok");
    let pll_dir = std::fs::read_dir(&job_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().starts_with("pll_"))
        .unwrap()
        .path();
    let raw_bytes = std::fs::read(pll_dir.join("raw/out/bundle.bin")).unwrap();
    assert_eq!(sha256_hex(&raw_bytes), payload_sha, "raw/ 原始产物字节不得被插件篡改");

    // 校验 deliverables.json 原子落盘且宿主补算 sha256 与文件实算一致
    let deliv_path = job_dir.join("att_1/result/deliverables.json");
    let deliv: Value = serde_json::from_str(&std::fs::read_to_string(&deliv_path).unwrap()).unwrap();
    assert_eq!(deliv["schemaVersion"], 1);
    assert_eq!(deliv["items"][0]["id"], "main-pkg");
    assert_eq!(
        deliv["items"][0]["sha256"],
        sha256_hex(b"delivered:prod-v1"),
        "宿主应自动补算普通交付物的真实 SHA-256: {deliv}"
    );

    // 3. 路径逃逸 ../../escape.ipa 必须被宿主守卫拒绝（退出码 6），且不得落盘 deliverables.json
    let esc_pull = Command::new(forge_bin())
        .args(["pull", "--task", "escape", "job_p2_4_escape"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(
        esc_pull.status.code(),
        Some(6),
        "deliverables 路径逃逸必须返回 LocalActionFailed(6): {}",
        String::from_utf8_lossy(&esc_pull.stderr)
    );
    assert!(
        !proj
            .join(".forge/local-actions/job_p2_4_escape/att_1/result/deliverables.json")
            .exists(),
        "路径逃逸被拒时不得写出 deliverables.json"
    );

    // 4. 错报 sha256 必须被宿主摘要核验拒绝（退出码 6）
    let bad_sha_pull = Command::new(forge_bin())
        .args(["pull", "--task", "bad-sha", "job_p2_4_badsha"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(bad_sha_pull.status.code(), Some(6));

    // 5. 同时写 script 和 plugin 在配置解析期被拒绝（退出码 2）
    std::fs::write(
        proj.join(".forge/config.toml"),
        format!(
            r#"
name = "demo"
manager_url = "{mgr_url}"
token = "fgp_test"
[tasks.conflict]
script = [["true"]]
[[tasks.conflict.hooks]]
on = "client"
phase = "after"
script = [["true"]]
plugin = "art-plug"
"#
        ),
    )
    .unwrap();
    let conflict = Command::new(forge_bin())
        .args(["run", "--task", "conflict", "--dry-run"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

// ── P2-5：凭据遮蔽、宿主保留键隔离、workspace 路径锁定、FORGE_PLUGIN_PATH 打标与防误提交 ──

#[test]
fn p2_5_security_env_masking_reserved_keys_workspace_escape_plugin_override_meta_and_main_redline() {
    let tmp = temp_dir("p2-5-security");
    let home = tmp.join("home");
    let proj = tmp.join("proj");
    let override_dir = tmp.join("override-bin");
    std::fs::create_dir_all(home.join(".forge")).unwrap();
    std::fs::create_dir_all(proj.join(".forge/plugins/sec-plug")).unwrap();
    std::fs::create_dir_all(&override_dir).unwrap();

    // 1. 编写仓内插件：严格 optionsSchema (additionalProperties=false) + cli.tool 导出全部 env
    std::fs::write(
        proj.join(".forge/plugins/sec-plug/plugin.cjs"),
        r#"#!/usr/bin/env node
const cmd = process.argv[2];
if (cmd === "manifest") {
  console.log(JSON.stringify({
    protocolVersion: 2,
    name: "sec-plug",
    version: "0.1.0",
    capabilities: ["cli.tool"],
    actions: [],
    optionsSchema: {
      type: "object",
      additionalProperties: false,
      required: ["allowedKey"],
      properties: { allowedKey: { type: "string" } }
    },
    tools: [{ name: "dump-env", description: "dump sanitized env" }]
  }));
  process.exit(0);
}

if (cmd === "tool" && process.argv[3] === "dump-env") {
  console.log(JSON.stringify(process.env));
  process.exit(0);
}
process.exit(2);
"#,
    )
    .unwrap();

    std::fs::write(
        proj.join(".forge/config.toml"),
        r#"
name = "sec-demo"
manager_url = "http://127.0.0.1:1"
token = "fgp_in_config_file"

[plugins.sec-plug]
enabled = true
source = "workspace"
command = ["node", ".forge/plugins/sec-plug/plugin.cjs"]
allowedKey = "ok-value"
"#,
    )
    .unwrap();

    // 1a. 宿主保留键（enabled/source/command）绝不进入 options，因此 additionalProperties=false 的 doctor 必须通过！
    let doc = Command::new(forge_bin())
        .args(["plugin", "doctor", "--output", "json"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(
        doc.status.code(),
        Some(0),
        "宿主保留键不应触发 additionalProperties=false 误报: {}\n{}",
        String::from_utf8_lossy(&doc.stdout),
        String::from_utf8_lossy(&doc.stderr)
    );

    // 1b. 凭据环境变量遮蔽：FORGE_TOKEN / FORGE_JOB_SECRET / 值以 fgp_ 或 fgr_ 开头的任意变量全部不可见
    let tool_out = Command::new(forge_bin())
        .args(["tool", "sec-plug:dump-env"])
        .current_dir(&proj)
        .env("HOME", &home)
        .env("FORGE_TOKEN", "plain-forge-token")
        .env("FORGE_JOB_SECRET", "plain-job-secret")
        .env("CUSTOM_PROJECT_CRED", "fgp_must_be_masked_123")
        .env("CUSTOM_RUNNER_CRED", "fgr_must_be_masked_456")
        .env("BENIGN_VAR", "keep-me")
        .output()
        .unwrap();
    assert_eq!(tool_out.status.code(), Some(0), "{}", String::from_utf8_lossy(&tool_out.stderr));
    let dumped_env: BTreeMap<String, String> =
        serde_json::from_slice(&tool_out.stdout).expect("应输出 JSON env 字典");
    assert!(!dumped_env.contains_key("FORGE_TOKEN"));
    assert!(!dumped_env.contains_key("FORGE_JOB_SECRET"));
    assert!(!dumped_env.contains_key("CUSTOM_PROJECT_CRED"));
    assert!(!dumped_env.contains_key("CUSTOM_RUNNER_CRED"));
    assert_eq!(dumped_env.get("BENIGN_VAR").map(String::as_str), Some("keep-me"));

    // 2. source = "workspace" 企图用 ../outside.py 或绝对路径逃逸 project_root 被拒绝
    let outside_py = tmp.join("outside.py");
    std::fs::write(&outside_py, "#!/usr/bin/env python3\n").unwrap();
    for bad_cmd in [
        r#"["python3", "../outside.py"]"#.to_string(),
        format!(r#"["python3", {:?}]"#, outside_py.display().to_string()),
    ] {
        std::fs::write(
            proj.join(".forge/config.toml"),
            format!(
                r#"
name = "sec-demo"
manager_url = "http://127.0.0.1:1"
token = "fgp_test"
[plugins.sec-plug]
enabled = true
source = "workspace"
command = {bad_cmd}
"#
            ),
        )
        .unwrap();
        let esc = Command::new(forge_bin())
            .args(["plugin", "doctor"])
            .current_dir(&proj)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert_eq!(
            esc.status.code(),
            Some(2),
            "workspace 路径逃逸 ({bad_cmd}) 必须被拒绝: stdout={} stderr={}",
            String::from_utf8_lossy(&esc.stdout),
            String::from_utf8_lossy(&esc.stderr)
        );
    }

    // 3. 命中 FORGE_PLUGIN_PATH 覆盖时：stderr 打印告警且 ReportMeta 落盘 pluginOverride = true
    let ov_exe = override_dir.join(if cfg!(windows) {
        "forge-plugin-ovtest.exe"
    } else {
        "forge-plugin-ovtest"
    });
    std::fs::write(
        &ov_exe,
        r#"#!/usr/bin/env node
if (process.argv.length === 3 && process.argv[2] === "manifest") {
  console.log(JSON.stringify({
    protocolVersion: 2,
    name: "ovtest",
    version: "0.1.0",
    capabilities: ["cli.tool"],
    actions: [],
    tools: []
  }));
  process.exit(0);
}
process.exit(2);
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ov_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        proj.join(".forge/config.toml"),
        r#"
name = "sec-demo"
manager_url = "http://127.0.0.1:1"
token = "fgp_test"
[plugins.ovtest]
enabled = true
"#,
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(proj.join(".forge/logs"));
    let ov_out = Command::new(forge_bin())
        .args(["plugin", "doctor"])
        .current_dir(&proj)
        .env("HOME", &home)
        .env("FORGE_PLUGIN_PATH", &override_dir)
        .output()
        .unwrap();
    assert_eq!(ov_out.status.code(), Some(0), "{}", String::from_utf8_lossy(&ov_out.stderr));
    assert!(
        String::from_utf8_lossy(&ov_out.stderr).contains("FORGE_PLUGIN_PATH"),
        "命中 FORGE_PLUGIN_PATH 必须在 stderr 醒目告警: {}",
        String::from_utf8_lossy(&ov_out.stderr)
    );
    // 读取 .forge/logs/*.meta.jsonl 验证 ReportMeta.pluginOverride == true
    let logs_dir = proj.join(".forge/logs");
    let meta_file = std::fs::read_dir(&logs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".meta.jsonl"))
        .expect("应落盘 .forge/logs/*.meta.jsonl");
    let meta_lines: Vec<Value> = std::fs::read_to_string(&meta_file)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    assert!(
        meta_lines
            .iter()
            .any(|m| m["pluginOverride"] == json!(true) && m["pluginOverridePaths"]["ovtest"].is_string()),
        "ReportMeta 必须记录 pluginOverride=true 与覆盖路径: {meta_lines:?}"
    );

    // 4. main.rs 防误提交红线：未识别顶层词仍本地 exit 2 零网络拒绝
    let bad_subcmd = Command::new(forge_bin())
        .args(["nonexistent-word-48"])
        .current_dir(&proj)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(bad_subcmd.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&tmp);
}

// ── P2-6：真实 v0.29.2 二进制双分支过渡验证（0 误构）──────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p2_6_real_v0_29_2_binary_dual_branch_compatibility_verification() {
    let explicit_env = std::env::var_os("FORGE_V0_29_2_BIN").filter(|v| !v.is_empty());
    let legacy_bin = if let Some(ref p) = explicit_env {
        PathBuf::from(p)
    } else {
        let Some(home_dir) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
        else {
            eprintln!("⚠ 跳过 P2-6：未设置 FORGE_V0_29_2_BIN 且无法定位 HOME");
            return;
        };
        home_dir.join(".local/bin/forge")
    };
    if !legacy_bin.is_file() {
        assert!(
            explicit_env.is_none(),
            "FORGE_V0_29_2_BIN 指定的基线二进制不存在: {}",
            legacy_bin.display()
        );
        eprintln!("⚠ 跳过 P2-6：当前环境不存在基线二进制 {}", legacy_bin.display());
        return;
    }
    let ver_out = Command::new(&legacy_bin).arg("--version").output().unwrap();
    let ver_str = String::from_utf8_lossy(&ver_out.stdout);
    if !ver_str.contains("0.29.2") {
        assert!(
            explicit_env.is_none(),
            "FORGE_V0_29_2_BIN 指定的基线二进制预期为 v0.29.2，实际: {ver_str}"
        );
        eprintln!(
            "⚠ 跳过 P2-6：默认探测到的 {} 版本为 {}（非 0.29.2，如需强制跑请设置 FORGE_V0_29_2_BIN）",
            legacy_bin.display(),
            ver_str.trim()
        );
        return;
    }

    let tmp = temp_dir("p2-6-v0292-compat");
    let home = tmp.join("home");
    std::fs::create_dir_all(home.join(".forge")).unwrap();

    // ── 分支 ②a：配置含 48 号新字段（variants / extends），真实 v0.29.2 命中 TaskConfig deny_unknown_fields 拒跑 ──
    {
        let proj = tmp.join("branch-2a-variants");
        std::fs::create_dir_all(proj.join(".forge")).unwrap();
        std::fs::write(
            proj.join(".forge/config.toml"),
            r#"
min_forge_version = "0.30.0"
name = "demo"
manager_url = "http://127.0.0.1:1"
token = "fgp_test"
[plugins.acme-app-ios]
enabled = true
source = "workspace"
command = ["python3", ".forge/plugins/acme-app-ios/plugin.py"]
[tasks.ios-sim]
default_variants = ["linux"]
[tasks.ios-sim.variants.linux]
script = [["true"]]
"#,
        )
        .unwrap();
        let out = Command::new(&legacy_bin)
            .args(["run", "--task", "ios-sim"])
            .current_dir(&proj)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "v0.29.2 面对含 variants 的配置必须以退出码 2 拒跑: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unknown field"),
            "v0.29.2 应命中 TaskConfig deny_unknown_fields: {stderr}"
        );
    }

    // 启动最小本地 Iroh + Manager harness，让真实 v0.29.2 走到 sync_inline → collect_enabled_plugins
    let mut cfg = ServerConfig::default();
    cfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    cfg.quic = None;
    let relay = RelayServer::spawn(cfg).await.unwrap();
    let relay_url: iroh::RelayUrl = format!("http://{}/", relay.http_addr().unwrap())
        .parse()
        .unwrap();
    let runner_ep = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![b"forge/data/1".to_vec()])
        .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay_url.clone()])))
        .bind()
        .await
        .unwrap();
    runner_ep.online().await;
    let direct_addrs: Vec<String> = runner_ep
        .bound_sockets()
        .into_iter()
        .map(|sa| std::net::SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), sa.port()).to_string())
        .collect();
    let descriptor = json!({
        "endpointId": runner_ep.id().to_string(),
        "relayUrls": [relay_url.to_string()],
        "directAddresses": direct_addrs,
        "dataPlaneVersions": [1],
        "updatedAt": 0
    });
    let serving_ep = runner_ep.clone();
    let serving_task = tokio::spawn(async move {
        while let Some(incoming) = serving_ep.accept().await {
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                let Ok((mut tx, mut rx)) = conn.accept_bi().await else { return };
                let Ok(ClientControlFrame::SessionOpen { .. }) = read_json_frame(&mut rx).await else { return };
                let _ = write_json_frame(
                    &mut tx,
                    &RunnerControlFrame::SessionAccepted {
                        session_id: "ses_p2_6".into(),
                        expires_at: 9_000_000_000_000,
                        accepted_operations: vec![
                            DataOperation::SyncWorkspaceInit,
                            DataOperation::SyncManifest,
                            DataOperation::SyncChangeset,
                            DataOperation::SyncFull,
                            DataOperation::WorkspaceReserve,
                        ],
                        limits: CapabilityLimits {
                            max_concurrent_streams: 16,
                            max_bulk_streams: 8,
                            max_request_bytes: 64 * 1024 * 1024,
                        },
                    },
                )
                .await;
                // 保持会话活跃直到客户端主动关闭
                let _ = conn.closed().await;
            });
        }
    });

    let ready_calls = Arc::new(AtomicUsize::new(0));
    let ready_ctr = ready_calls.clone();
    let desc_ws = descriptor.clone();
    let relay_for_params = relay_url.clone();
    let app = Router::new()
        .route(
            "/v1/devices/me/network-parameters",
            get(move || {
                let r = relay_for_params.clone();
                async move {
                    Json(json!({
                        "dataPlaneWireVersion": 1,
                        "alpn": "forge/data/1",
                        "relayUrls": [r.to_string()],
                        "relayAuthToken": null,
                        "capabilityKeys": [{ "kid": "cap-key-0000000000000001", "publicKey": "a".repeat(64), "notBefore": 0, "notAfter": null }],
                        "endpointAddressTtlSeconds": 120
                    }))
                }
            }),
        )
        .route(
            "/v1/network/workspace-capabilities",
            post(move |Json(body): Json<Value>| {
                let d = desc_ws.clone();
                async move {
                    Json(json!({
                        "capability": format!("fgc1.{}", body["clientEndpointId"].as_str().unwrap_or("x")),
                        "runnerId": "run_p2_6",
                        "runnerEndpoint": d,
                        "expiresAt": 9_000_000_000_000u64
                    }))
                }
            }),
        )
        .route(
            "/v1/builds",
            post(|| async {
                Json(json!({
                    "jobId": "job_p2_6_legacy",
                    "jobSecret": "js_1",
                    "status": "leased",
                    "runner": { "id": "run_p2_6", "name": "mock", "httpUrl": "http://127.0.0.1:1" },
                    "wsPath": "/tmp/ws",
                    "leaseUntil": 9_000_000_000_000u64,
                    "workspaceQueuePosition": 0,
                    "runnerQueuePosition": null,
                    "etaSeconds": null
                }))
            }),
        )
        .route("/v1/builds/{id}/lease", put(|| async { Json(json!({ "leaseUntil": 9_000_000_000_000u64 })) }))
        .route("/v1/builds/{id}", delete(|| async { Json(json!({ "jobId": "job_p2_6_legacy", "status": "canceled" })) }))
        .route(
            "/v1/builds/{id}/ready",
            post(move || {
                let c = ready_ctr.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "status": "queued", "runnerQueuePosition": 0, "etaSeconds": null }))
                }
            }),
        )
        .route(
            "/v1/plugins/acme-app-ios/latest",
            get(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "code": "RELEASE_STORE_EMPTY", "error": "插件尚未发布到 Manager" })),
                )
            }),
        );
    let (mgr_url, http_srv) = spawn_http(app).await;

    // 准备不含 TaskConfig 新字段、仅配置 [plugins.acme-app-ios] 的临时工程
    let proj_legacy = tmp.join("branch-legacy-run");
    std::fs::create_dir_all(proj_legacy.join(".forge")).unwrap();
    std::fs::write(proj_legacy.join("hello.txt"), "src").unwrap();
    std::fs::write(
        proj_legacy.join(".forge/config.toml"),
        format!(
            r#"
name = "demo"
manager_url = "{mgr_url}"
token = "fgp_test"
[plugins.acme-app-ios]
enabled = true
source = "workspace"
command = ["python3", ".forge/plugins/acme-app-ios/plugin.py"]
"#
        ),
    )
    .unwrap();

    // ── 分支 ①：设 FORGE_PLUGIN_PATH 指向包装了真实 acme-app-ios plugin.py 的可执行文件 ──
    let ov_dir = tmp.join("legacy-ov");
    std::fs::create_dir_all(&ov_dir).unwrap();
    let plugin_py = repo_root().join("experiments/ios-linux/acme-app/.forge/plugins/acme-app-ios/plugin.py");
    let wrapper = ov_dir.join("forge-plugin-acme-app-ios");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec python3 {:?} \"$@\"\n", plugin_py.display().to_string()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out_b1 = Command::new(&legacy_bin)
        .args(["run", "echo", "hi"])
        .current_dir(&proj_legacy)
        .env("HOME", &home)
        .env("FORGE_PLUGIN_PATH", &ov_dir)
        .output()
        .unwrap();
    assert!(!out_b1.status.success(), "分支① v0.29.2 应因防御性 collect 失败退出");
    let stderr_b1 = String::from_utf8_lossy(&out_b1.stderr);
    assert!(
        stderr_b1.contains("forge update") && stderr_b1.contains("请先运行"),
        "分支① v0.29.2 应展示 acme-app-ios 防御性 collect 升级提示: {stderr_b1}"
    );

    // ── 分支 ②b：未设 FORGE_PLUGIN_PATH 且未发布到 Manager => v0.29.2 命中 RELEASE_STORE_EMPTY 安全拒跑 ──
    let out_b2 = Command::new(&legacy_bin)
        .args(["run", "echo", "hi"])
        .current_dir(&proj_legacy)
        .env("HOME", &home)
        .env_remove("FORGE_PLUGIN_PATH")
        .output()
        .unwrap();
    assert!(!out_b2.status.success(), "分支②b v0.29.2 应因 RELEASE_STORE_EMPTY 安全拒跑");
    let stderr_b2 = String::from_utf8_lossy(&out_b2.stderr);
    assert!(
        stderr_b2.contains("RELEASE_STORE_EMPTY") || stderr_b2.contains("503"),
        "分支②b v0.29.2 应命中 Manager 插件缺失报错: {stderr_b2}"
    );
    assert_eq!(
        ready_calls.load(Ordering::SeqCst),
        0,
        "v0.29.2 两条过渡分支均必须 0 误构（POST /ready 调用次数严格为 0）"
    );

    runner_ep.close().await;
    serving_task.abort();
    http_srv.abort();
    let _ = relay.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}
