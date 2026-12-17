//! 真实产品 connect_iroh + relay + QUIC 帧回归；manager/runner 为协议 fixture，签名守卫另有独立测试。
use super::*;
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    routing::{get, post},
};
use forge_proto::{
    data_plane::*,
    framing::{read_json_frame, write_json_frame},
};
use iroh::{Endpoint, RelayMap, RelayMode, SecretKey, endpoint::presets};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use serde_json::{Value, json};
use std::sync::Mutex;
use tokio::time::timeout;

async fn roundtrip(transport: &SelectedTransport) -> Result<()> {
    let value = timeout(
        Duration::from_secs(5),
        transport.as_transport().manifest_version("proj", "rules"),
    )
    .await??
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(value.manifest_version == 42, "真实响应不符");
    println!("产品 manifest_version 实际回传=42");
    Ok(())
}

#[tokio::test]
async fn concurrent_transports_keep_machine_identity_and_do_not_steal_relay() -> Result<()> {
    // lib test 的 forge_home 已隔离，不能落到用户真实 ~/.forge。
    let path = crate::config::endpoint_secret_path()?;
    let machine = EndpointIdentity::load_or_create(&path)?.endpoint_id();
    let before = std::fs::read(&path)?;
    let mut cfg = ServerConfig::default();
    cfg.relay = Some(RelayConfig::new(([127, 0, 0, 1], 0)));
    cfg.quic = None;
    let relay = Server::spawn(cfg)
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    let url: iroh::RelayUrl = format!("http://{}/", relay.http_addr().unwrap()).parse()?;
    let runner = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![FORGE_DATA_ALPN.to_vec()])
        .clear_ip_transports()
        .relay_mode(RelayMode::Custom(RelayMap::from_iter([url.clone()])))
        .bind()
        .await?;
    let issued = Arc::new(Mutex::new(Vec::<Value>::new()));
    let records = issued.clone();
    let descriptor = json!({"endpointId":runner.id().to_string(),"relayUrls":[url.to_string()],"directAddresses":[],"dataPlaneVersions":[1],"updatedAt":0});
    let params = json!({"dataPlaneWireVersion":1,"alpn":"forge/data/1","relayUrls":[url.to_string()],"relayAuthToken":null,
        "capabilityKeys":[{"kid":"cap-key-0000000000000001","publicKey":"a".repeat(64),"notBefore":0,"notAfter":null}],"endpointAddressTtlSeconds":120});
    let app = Router::new().route("/v1/devices/me/network-parameters", get(move || { let p=params.clone(); async move { Json(p) } }))
        .route("/v1/network/workspace-capabilities", post(move |Json(body): Json<Value>| {
            let descriptor=descriptor.clone(); let records=records.clone();
            async move {
                records.lock().unwrap().push(body.clone());
                // fixture 的不透明票据保存实际公钥，接收侧必须和真实 QUIC remote_id 对比。
                Json(json!({"capability":format!("fgc1.{}",body["clientEndpointId"].as_str().unwrap()),"runnerId":"run_test",
                    "runnerEndpoint":descriptor,"expiresAt":9_000_000_000_000u64}))
            }
        }));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let manager = ManagerClient::new(format!("http://{}", listener.local_addr()?));
    let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server_ep = runner.clone();
    let serving = tokio::spawn(async move {
        let mut children = tokio::task::JoinSet::new();
        while let Some(incoming) = server_ep.accept().await {
            children.spawn(async move {
                let conn = incoming.await?;
                let (mut tx, mut rx) = conn.accept_bi().await?;
                let open: ClientControlFrame = read_json_frame(&mut rx).await?;
                let ClientControlFrame::SessionOpen { capability, .. } = open else {
                    anyhow::bail!("预期 SessionOpen")
                };
                ensure!(
                    capability == format!("fgc1.{}", conn.remote_id()),
                    "票据绑定与真实 QUIC 身份不一致"
                );
                write_json_frame(
                    &mut tx,
                    &RunnerControlFrame::SessionAccepted {
                        session_id: "ses_concurrent".into(),
                        expires_at: 9_000_000_000_000,
                        accepted_operations: vec![DataOperation::SyncManifestVersion],
                        limits: CapabilityLimits {
                            max_concurrent_streams: 8,
                            max_bulk_streams: 4,
                            max_request_bytes: 1024,
                        },
                    },
                )
                .await?;
                while let Ok((mut tx, mut rx)) = conn.accept_bi().await {
                    let header: DataRequestHeader = read_json_frame(&mut rx).await?;
                    ensure!(
                        header.operation == DataOperation::SyncManifestVersion,
                        "非预期operation"
                    );
                    let bytes = br#"{"manifestVersion":42,"entries":[]}"#;
                    write_json_frame(
                        &mut tx,
                        &DataResponseHeader {
                            request_id: header.request_id,
                            status: ResponseStatus::Ok,
                            mode: ResponseMode::Fixed,
                            body_length: Some(bytes.len() as u64),
                            code: None,
                            message: None,
                            metadata: json!({}),
                        },
                    )
                    .await?;
                    tx.write_all(bytes).await?;
                    tx.finish()?;
                }
                Ok::<_, anyhow::Error>(())
            });
        }
        children.abort_all();
        while children.join_next().await.is_some() {}
    });
    let mut first = None;
    let mut second = None;
    let outcome = timeout(Duration::from_secs(35), async {
        let scope = || SessionScope::Workspace {
            project: "proj".into(),
            job_id: "job_test".into(),
            workspace_tag: "wst_test".into(),
        };
        first = Some(
            connect_iroh(
                &manager,
                "test-project",
                scope(),
                vec![DataOperation::SyncManifestVersion],
                true,
                "run_test",
            )
            .await?,
        );
        roundtrip(first.as_ref().unwrap()).await?;
        second = Some(
            connect_iroh(
                &manager,
                "test-project",
                scope(),
                vec![DataOperation::SyncManifestVersion],
                true,
                "run_test",
            )
            .await?,
        );
        roundtrip(second.as_ref().unwrap()).await?;
        // 必须先测真实旧流：旧实现会在这里超时，不能仅靠随机ID断言证明修复。
        roundtrip(first.as_ref().unwrap()).await?;
        let requests = issued.lock().unwrap().clone();
        ensure!(requests.len() == 2, "应签发两次");
        ensure!(
            requests[0]["clientEndpointId"] != requests[1]["clientEndpointId"],
            "传输身份发生复用"
        );
        for r in requests {
            ensure!(r["machineEndpointId"] == machine, "持久观测身份变了");
        }
        first.take().unwrap().shutdown().await;
        roundtrip(second.as_ref().unwrap()).await?;
        ensure!(std::fs::read(&path)? == before, "持久身份文件不应改变");
        Ok::<_, anyhow::Error>(())
    })
    .await;
    if let Some(t) = first {
        t.shutdown().await;
    }
    if let Some(t) = second {
        t.shutdown().await;
    }
    runner.close().await;
    serving.await?;
    http.abort();
    let _ = http.await;
    relay
        .shutdown()
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    println!("产品并发回归资源已回收 result={outcome:?}");
    outcome??;
    Ok(())
}
