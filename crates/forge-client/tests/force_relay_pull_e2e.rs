//! `--force-relay` 全链路端到端反证集成测试（真实 `forge` 二进制 + 本地 `iroh_relay` + 真实 QUIC）。
//!
//! # 它要证明什么
//!
//! 线上复现（forge v0.25.5）：`forge --force-relay run ...` 提交与同步走了 relay，但构建成功后
//! `run.rs → pull.rs` 的自动 `auto-pull` 丢失了 `--force-relay`，导致拉取产物时仍走内网 IP 直连。
//! 同时 `forge --force-relay pull <job_id>` / `forge pull --force-relay <job_id>` 也因 `main.rs`
//! 未将顶层 `run.force_relay` 透传进 `PullArgs` 而静默忽略该开关。
//!
//! # 为什么需要真实 `iroh_relay` + 真实 `forge` 子进程
//!
//! 1. 纯测 `build_auto_pull_args` / `effective_force_relay` 证明不了 `main.rs → pull.rs` 与
//!    `run.rs → pull::run_with_output → select_transport → ClientEndpoint::bind` 的完整接线；
//! 2. 假 runner 同时开启 `127.0.0.1` direct 地址与本地 `iroh_relay`：
//!    - 不带 `--force-relay` 时（对照组），客户端确实会经由 `127.0.0.1` 发现并使用 `ip` 路径；
//!    - 带 `--force-relay` 时，客户端 `clear_ip_transports()`，观测上报 `networkPath.finalPaths`
//!      绝不会出现任何 `kind == "ip"` 路径，且选中路径为 `kind == "relay"`，同时 `.meta.jsonl`
//!      中记录 `force_relay: true`。

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::extract::Path as AxumPath;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use forge_proto::data_plane::{
    CapabilityLimits, ClientControlFrame, DataOperation, DataRequestHeader,
    DataResponseHeader, LogStreamFrame, ResponseMode, ResponseStatus, RunnerControlFrame,
};
use forge_proto::framing::{read_json_frame, write_json_frame};
use iroh::endpoint::presets;
use iroh::{Endpoint, RelayMap, RelayMode, SecretKey};
use iroh_relay::server::{RelayConfig, Server as RelayServer, ServerConfig};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const FORGE_DATA_ALPN: &[u8] = b"forge/data/1";
const ARTIFACT_BYTES: &[u8] = b"relay-verified-artifact-payload-for-force-relay-e2e";

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let i = SEQ.fetch_add(1, Ordering::SeqCst);
    let d = PathBuf::from("/tmp").join(format!(
        "forge-force-relay-e2e-{tag}-{}-{i}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("创建临时目录失败");
    std::fs::canonicalize(&d).expect("canonicalize 失败")
}

fn artifact_sha256_hex() -> String {
    let mut hasher = Sha256::new();
    hasher.update(ARTIFACT_BYTES);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

struct TestHarness {
    relay: RelayServer,
    runner: Endpoint,
    serving_task: tokio::task::JoinHandle<()>,
    manager_url: String,
    http_task: tokio::task::JoinHandle<()>,
    observations: Arc<Mutex<Vec<(String, Value)>>>,
}

impl TestHarness {
    async fn start() -> Result<Self> {
        let mut cfg = ServerConfig::default();
        cfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        cfg.quic = None;
        let relay = RelayServer::spawn(cfg)
            .await
            .map_err(|e| anyhow::anyhow!("启动本地 iroh_relay 失败: {e:#}"))?;
        let relay_url: iroh::RelayUrl = format!("http://{}/", relay.http_addr().unwrap())
            .parse()
            .context("解析 relay URL 失败")?;

        // 故意不调 clear_ip_transports()：让 runner 同时具备 127.0.0.1 IP 直连与 relay 路径。
        // 这样对照组（不传 --force-relay）能走 ip 路径，从而反证 --force-relay 的有效性。
        let runner = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::generate())
            .alpns(vec![FORGE_DATA_ALPN.to_vec()])
            .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay_url.clone()])))
            .bind()
            .await
            .context("绑定假 runner Iroh Endpoint 失败")?;
        runner.online().await;

        let direct_addrs: Vec<String> = runner
            .bound_sockets()
            .into_iter()
            .map(|sa| std::net::SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), sa.port()).to_string())
            .collect();
        ensure!(!direct_addrs.is_empty(), "测试 runner 必须绑定至少一个本地 UDP 端口");

        let descriptor = json!({
            "endpointId": runner.id().to_string(),
            "relayUrls": [relay_url.to_string()],
            "directAddresses": direct_addrs,
            "dataPlaneVersions": [1],
            "updatedAt": 0
        });

        let serving_ep = runner.clone();
        let serving_task = tokio::spawn(async move {
            let mut children = tokio::task::JoinSet::new();
            while let Some(incoming) = serving_ep.accept().await {
                children.spawn(async move {
                    if let Err(err) = handle_runner_connection(incoming).await {
                        eprintln!("[force_relay_pull_e2e] runner 连接处理异常: {err:#}");
                    }
                });
            }
            children.abort_all();
            while children.join_next().await.is_some() {}
        });

        let observations: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let status_calls = Arc::new(AtomicUsize::new(0));
        let artifact_sha = artifact_sha256_hex();

        let obs_ref = observations.clone();
        let desc_ws = descriptor.clone();
        let desc_job = descriptor.clone();
        let sha_snapshot = artifact_sha.clone();
        let status_calls_ref = status_calls.clone();

        let app = Router::new()
            .route(
                "/v1/devices/me/network-parameters",
                get(move || {
                    let relay_url = relay_url.clone();
                    async move {
                        Json(json!({
                            "dataPlaneWireVersion": 1,
                            "alpn": "forge/data/1",
                            "relayUrls": [relay_url.to_string()],
                            "relayAuthToken": null,
                            "capabilityKeys": [{
                                "kid": "cap-key-0000000000000001",
                                "publicKey": "a".repeat(64),
                                "notBefore": 0,
                                "notAfter": null
                            }],
                            "endpointAddressTtlSeconds": 120
                        }))
                    }
                }),
            )
            .route(
                "/v1/network/workspace-capabilities",
                post(move |Json(body): Json<Value>| {
                    let desc_ws = desc_ws.clone();
                    async move {
                        Json(json!({
                            "capability": format!("fgc1.{}", body["clientEndpointId"].as_str().unwrap_or("unknown")),
                            "runnerId": "run_test1",
                            "runnerEndpoint": desc_ws,
                            "expiresAt": 9_000_000_000_000u64
                        }))
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/data-capabilities",
                post(move |Json(body): Json<Value>| {
                    let desc_job = desc_job.clone();
                    async move {
                        Json(json!({
                            "capability": format!("fgc1.{}", body["clientEndpointId"].as_str().unwrap_or("unknown")),
                            "runnerId": "run_test1",
                            "runnerEndpoint": desc_job,
                            "expiresAt": 9_000_000_000_000u64
                        }))
                    }
                }),
            )
            .route(
                "/v1/builds",
                post(move || {
                    status_calls_ref.store(0, Ordering::SeqCst);
                    async move {
                        Json(json!({
                            "jobId": "job_e2e_run1",
                            "jobSecret": "js_e2e_1",
                            "status": "leased",
                            "runner": {"id": "run_test1", "name": "runner-e2e", "httpUrl": "http://127.0.0.1:1"},
                            "wsPath": "/tmp/ws",
                            "leaseUntil": 9_000_000_000_000u64,
                            "workspaceQueuePosition": 0,
                            "runnerQueuePosition": null,
                            "etaSeconds": null
                        }))
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/lease",
                put(|| async { Json(json!({"leaseUntil": 9_000_000_000_000u64})) }),
            )
            .route(
                "/v1/builds/{id}/ready",
                post(|| async {
                    Json(json!({"status": "queued", "runnerQueuePosition": 0, "etaSeconds": null}))
                }),
            )
            .route(
                "/v1/builds/{id}",
                get(move |AxumPath(job_id): AxumPath<String>| {
                    let sha_snapshot = sha_snapshot.clone();
                    let status_calls = status_calls.clone();
                    async move {
                        // 对于独立的 pull 测试 job_id（含 "pull"），直接返回 succeeded；
                        // 对于 run 提交的 job，第一次查询返回 running，之后返回 succeeded。
                        let status = if job_id.contains("pull") || status_calls.fetch_add(1, Ordering::SeqCst) > 0 {
                            "succeeded"
                        } else {
                            "running"
                        };
                        Json(json!({
                            "jobId": job_id,
                            "project": "force-relay-e2e",
                            "command": ["echo", "ok"],
                            "artifacts": [{
                                "downloadUrl": "http://127.0.0.1:1/ignored",
                                "index": 0,
                                "name": "out.bin",
                                "relativePath": "build/out.bin",
                                "sha256": sha_snapshot,
                                "size": ARTIFACT_BYTES.len()
                            }],
                            "status": status,
                            "timeline": {"createdAt": 1_700_000_000_000u64},
                            "jobSecret": "js_e2e_1",
                            "runner": {"id": "run_test1", "name": "runner-e2e", "httpUrl": "http://127.0.0.1:1"},
                            "workspaceQueuePosition": null,
                            "runnerQueuePosition": null,
                            "etaSeconds": null,
                            "uncertainSince": null,
                            "syncStats": null,
                            "allocationStats": null,
                            "executionStats": null,
                            "error": null,
                            "errorCode": null,
                            "jobSecretExpiresAt": null
                        }))
                    }
                }),
            )
            .route(
                "/v1/builds/{id}/artifact-pull-observations",
                post(move |AxumPath(job_id): AxumPath<String>, Json(body): Json<Value>| {
                    let obs_ref = obs_ref.clone();
                    async move {
                        obs_ref.lock().unwrap().push((job_id, body));
                        Json(json!({"accepted": true, "receivedCount": 1}))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let manager_url = format!("http://{}", listener.local_addr()?);
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Ok(Self {
            relay,
            runner,
            serving_task,
            manager_url,
            http_task,
            observations,
        })
    }

    fn take_observations(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *self.observations.lock().unwrap())
    }

    async fn shutdown(self) {
        self.runner.close().await;
        self.serving_task.abort();
        let _ = self.serving_task.await;
        self.http_task.abort();
        let _ = self.http_task.await;
        let _ = self.relay.shutdown().await;
    }
}

async fn handle_runner_connection(incoming: iroh::endpoint::Incoming) -> Result<()> {
    let conn = incoming.await?;
    let (mut ctrl_tx, mut ctrl_rx) = conn.accept_bi().await?;
    let open: ClientControlFrame = read_json_frame(&mut ctrl_rx).await?;
    let ClientControlFrame::SessionOpen { .. } = open else {
        anyhow::bail!("预期 SessionOpen");
    };
    write_json_frame(
        &mut ctrl_tx,
        &RunnerControlFrame::SessionAccepted {
            session_id: "ses_e2e".into(),
            expires_at: 9_000_000_000_000,
            accepted_operations: vec![
                DataOperation::SyncWorkspaceInit,
                DataOperation::SyncManifestVersion,
                DataOperation::SyncManifest,
                DataOperation::SyncChangeset,
                DataOperation::SyncFull,
                DataOperation::WorkspaceReserve,
                DataOperation::JobLogs,
                DataOperation::JobArtifact,
            ],
            limits: CapabilityLimits {
                max_concurrent_streams: 16,
                max_bulk_streams: 8,
                max_request_bytes: 64 * 1024 * 1024,
            },
        },
    )
    .await?;

    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        let header: DataRequestHeader = read_json_frame(&mut recv).await?;
        // 消费掉请求体，避免对端写流阻塞或报 Reset
        if header.body_length > 0 {
            let mut drain = vec![0u8; header.body_length as usize];
            recv.read_exact(&mut drain).await?;
        }
        match header.operation {
            DataOperation::SyncWorkspaceInit => {
                send_fixed_json(
                    &mut send,
                    &header.request_id,
                    &json!({"syncRulesHash": "sha256:test", "manifestVersion": 1, "rebuilt": true}),
                )
                .await?;
            }
            DataOperation::SyncManifestVersion => {
                send_fixed_json(&mut send, &header.request_id, &json!({"manifestVersion": 1})).await?;
            }
            DataOperation::SyncManifest => {
                send_fixed_json(
                    &mut send,
                    &header.request_id,
                    &json!({"manifestVersion": 1, "entries": []}),
                )
                .await?;
            }
            DataOperation::SyncChangeset | DataOperation::SyncFull => {
                send_fixed_json(&mut send, &header.request_id, &json!({"manifestVersion": 2})).await?;
            }
            DataOperation::WorkspaceReserve => {
                send_fixed_json(
                    &mut send,
                    &header.request_id,
                    &json!({"reservationId": "rsv_1", "manifestVersion": 2, "expiresAt": 9_000_000_000_000u64}),
                )
                .await?;
            }
            DataOperation::JobLogs => {
                write_json_frame(
                    &mut send,
                    &DataResponseHeader {
                        request_id: header.request_id.clone(),
                        status: ResponseStatus::Ok,
                        mode: ResponseMode::Framed,
                        body_length: None,
                        code: None,
                        message: None,
                        metadata: json!({}),
                    },
                )
                .await?;
                write_json_frame(&mut send, &LogStreamFrame::Log { seq: 1, line: "E2E BUILD OK".into() }).await?;
                write_json_frame(&mut send, &LogStreamFrame::Done { final_seq: 1 }).await?;
                send.finish()?;
            }
            DataOperation::JobArtifact => {
                write_json_frame(
                    &mut send,
                    &DataResponseHeader {
                        request_id: header.request_id.clone(),
                        status: ResponseStatus::Ok,
                        mode: ResponseMode::Fixed,
                        body_length: Some(ARTIFACT_BYTES.len() as u64),
                        code: None,
                        message: None,
                        metadata: json!({"totalSize": ARTIFACT_BYTES.len(), "offset": 0}),
                    },
                )
                .await?;
                tokio::io::AsyncWriteExt::write_all(&mut send, ARTIFACT_BYTES).await?;
                send.finish()?;
            }
            other => anyhow::bail!("非预期 operation: {other:?}"),
        }
    }
    Ok(())
}

async fn send_fixed_json<W: tokio::io::AsyncWrite + Unpin>(
    send: &mut W,
    request_id: &str,
    payload: &Value,
) -> Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    write_json_frame(
        send,
        &DataResponseHeader {
            request_id: request_id.to_string(),
            status: ResponseStatus::Ok,
            mode: ResponseMode::Fixed,
            body_length: Some(bytes.len() as u64),
            code: None,
            message: None,
            metadata: json!({}),
        },
    )
    .await?;
    tokio::io::AsyncWriteExt::write_all(send, &bytes).await?;
    Ok(())
}

fn setup_project_and_home(tag: &str, manager_url: &str) -> (PathBuf, PathBuf) {
    let home = temp_dir(&format!("{tag}-home"));
    let project = temp_dir(&format!("{tag}-proj"));
    std::fs::create_dir_all(home.join(".forge")).unwrap();
    // 显式写 force_relay = false：确保只有命令行 --force-relay 能让本次走 relay-only。
    std::fs::write(
        home.join(".forge/config.toml"),
        "[network]\nmode = \"iroh-only\"\nforce_relay = false\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.join(".forge")).unwrap();
    std::fs::write(
        project.join(".forge/config.toml"),
        format!(
            "name = \"force-relay-e2e\"\ntoken = \"fgp_test_token\"\nmanager_url = \"{manager_url}\"\n\n\
             [images.build]\nsource = \"registry\"\nimage = \"alpine:latest\"\n\n\
             [run]\nimage = \"build\"\nartifacts = [\"build/out.bin\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(project.join("input.txt"), "hello forge").unwrap();
    (project, home)
}

fn run_forge(project: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(args)
        .current_dir(project)
        .env("HOME", home)
        // 避免测试环境中被外层预分配 id 或 LNP debug 干扰
        .env_remove("FORGE_INVOCATION_ID")
        .output()
        .expect("执行 forge 二进制失败")
}

fn read_meta_force_relay(project: &Path, job_id: &str) -> Option<bool> {
    let path = project.join(".forge/logs").join(format!("{job_id}.meta.jsonl"));
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()));
    let last_line = raw.lines().last().expect("meta.jsonl 至少应有一行");
    let v: Value = serde_json::from_str(last_line).expect("meta.jsonl 行应为合法 JSON");
    v.get("force_relay").and_then(|x| x.as_bool())
}

fn path_kinds(obs: &Value) -> (Vec<String>, HashSet<String>) {
    let final_paths = obs["networkPath"]["finalPaths"]
        .as_array()
        .expect("networkPath.finalPaths 应为数组");
    let mut selected_kinds = Vec::new();
    let mut all_kinds = HashSet::new();
    for p in final_paths {
        let kind = p["kind"].as_str().expect("path.kind 应为字符串").to_string();
        all_kinds.insert(kind.clone());
        if p["selected"].as_bool() == Some(true) {
            selected_kinds.push(kind);
        }
    }
    (selected_kinds, all_kinds)
}

#[tokio::test(flavor = "multi_thread")]
async fn force_relay_flag_controls_standalone_pull_and_run_auto_pull() -> Result<()> {
    let harness = TestHarness::start().await?;
    let res = tokio::time::timeout(Duration::from_secs(60), async {
        // 用例 A：独立 `forge --force-relay pull <job_id>`
        {
            let (project, home) = setup_project_and_home("standalone-forced", &harness.manager_url);
            let out = run_forge(&project, &home, &["--force-relay", "pull", "job_pull_forced"]);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "用例 A 失败: {combined}");
            let out_file = project.join(".forge/outputs/build/out.bin");
            let pulled = if out_file.exists() {
                std::fs::read(&out_file).with_context(|| format!("读取 {} 失败", out_file.display()))?
            } else {
                let alt = project.join(".forge/outputs/out.bin");
                std::fs::read(&alt).with_context(|| format!("读取 {} 与 {} 均失败; combined={combined}", out_file.display(), alt.display()))?
            };
            assert_eq!(pulled, ARTIFACT_BYTES);
            assert_eq!(
                read_meta_force_relay(&project, "job_pull_forced"),
                Some(true),
                "独立 pull --force-relay 必须在 .meta.jsonl 记录 force_relay=true"
            );

            let obs = harness.take_observations();
            assert_eq!(obs.len(), 1, "应上报 1 条 artifact-pull-observations，实际: {obs:?}");
            assert_eq!(obs[0].0, "job_pull_forced");
            assert_eq!(obs[0].1["trigger"], "manual");
            let (selected, all_kinds) = path_kinds(&obs[0].1);
            assert!(
                !all_kinds.contains("ip"),
                "用例 A 带 --force-relay 时 finalPaths 绝不能包含 ip 路径，实际: {:?}",
                obs[0].1["networkPath"]["finalPaths"]
            );
            assert!(
                selected.iter().any(|k| k == "relay"),
                "用例 A 必须选中 relay 路径，实际: {selected:?}"
            );
            let _ = std::fs::remove_dir_all(&project);
            let _ = std::fs::remove_dir_all(&home);
        }

        // 用例 B（对照组）：独立 `forge pull <job_id>` 不带 `--force-relay`，证明本地确实会发现 ip 路径
        {
            let (project, home) = setup_project_and_home("standalone-normal", &harness.manager_url);
            let out = run_forge(&project, &home, &["pull", "job_pull_normal"]);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "用例 B 对照组失败: {combined}");
            assert_eq!(
                read_meta_force_relay(&project, "job_pull_normal"),
                Some(false),
                "不带 --force-relay 时 .meta.jsonl 应记录 force_relay=false"
            );

            let obs = harness.take_observations();
            assert_eq!(obs.len(), 1);
            let (_selected, all_kinds) = path_kinds(&obs[0].1);
            assert!(
                all_kinds.contains("ip"),
                "对照组不带 --force-relay 时同机应发现 ip 路径（防假绿），实际: {:?}",
                obs[0].1["networkPath"]["finalPaths"]
            );
            let _ = std::fs::remove_dir_all(&project);
            let _ = std::fs::remove_dir_all(&home);
        }

        // 用例 C：`forge --force-relay run -- echo ok` 自动 auto-pull
        {
            let (project, home) = setup_project_and_home("run-auto-pull", &harness.manager_url);
            let out = run_forge(&project, &home, &["--force-relay", "run", "--", "echo", "ok"]);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "用例 C (`forge --force-relay run`) 失败: {combined}");
            let out_file = project.join(".forge/outputs/build/out.bin");
            let pulled = if out_file.exists() {
                std::fs::read(&out_file).with_context(|| format!("读取 {} 失败", out_file.display()))?
            } else {
                let alt = project.join(".forge/outputs/out.bin");
                std::fs::read(&alt).with_context(|| format!("读取 {} 与 {} 均失败; combined={combined}", out_file.display(), alt.display()))?
            };
            assert_eq!(pulled, ARTIFACT_BYTES);
            assert_eq!(
                read_meta_force_relay(&project, "job_e2e_run1"),
                Some(true),
                "forge --force-relay run 必须在 .meta.jsonl 记录 force_relay=true"
            );

            let obs = harness.take_observations();
            assert_eq!(obs.len(), 1, "run 自动拉取应上报 1 条 artifact-pull-observations，实际: {obs:?}");
            assert_eq!(obs[0].0, "job_e2e_run1");
            assert_eq!(obs[0].1["trigger"], "auto", "必须是由 run 触发的 auto pull");
            let (selected, all_kinds) = path_kinds(&obs[0].1);
            assert!(
                !all_kinds.contains("ip"),
                "用例 C 带 --force-relay 时 auto-pull 的 finalPaths 绝不能包含 ip 路径，实际: {:?}",
                obs[0].1["networkPath"]["finalPaths"]
            );
            assert!(
                selected.iter().any(|k| k == "relay"),
                "用例 C auto-pull 必须选中 relay 路径，实际: {selected:?}"
            );
            let _ = std::fs::remove_dir_all(&project);
            let _ = std::fs::remove_dir_all(&home);
        }

        Ok::<_, anyhow::Error>(())
    })
    .await;

    harness.shutdown().await;
    res??;
    Ok(())
}
