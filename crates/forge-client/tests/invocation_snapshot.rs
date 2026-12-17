//! 显式历史调用读取：缺失快照必须响亮失败，不得回读当前 TOML 凑出一份新配置。
use forge_client::api::ManagerClient;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn fetch_fixture(include_invocation: bool) -> anyhow::Result<serde_json::Value> {
    let mut snapshot: serde_json::Value = serde_json::from_str(include_str!("../../../fixtures/protocol/valid/manager-client/build-snapshot-running.json"))?;
    if include_invocation {
        let plan = serde_json::json!({"beforeScript": [["prepare", "a b"]], "script": [["build"], ["verify"]]});
        snapshot["command"] = serde_json::json!([]);
        snapshot["executionPlan"] = plan.clone();
        snapshot["invocation"] = serde_json::json!({
            "command": [], "artifacts": ["out.bin"], "imageTag": null,
            "config": {"mounts": [], "dockerArgs": {}, "env": {"MODE":"frozen"}, "sync":{"exclude":[]},
                "image":{"source":"none"}, "relay":{"enabled":false,"role":"client"}, "tags":["ios"], "executionPlan":plan}
        });
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop { let mut byte=[0]; socket.read_exact(&mut byte).await.unwrap(); request.push(byte[0]); if request.ends_with(b"\r\n\r\n") { break; } }
        let raw = String::from_utf8(request).unwrap();
        assert!(raw.starts_with("GET /v1/builds/job_snapshot?includeInvocation=1 HTTP/1.1"), "{raw}");
        let body=serde_json::to_string(&snapshot).unwrap();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
    });
    let client = ManagerClient::new(format!("http://{addr}"));
    let response = client.get_build_with_invocation("fixture-token", "job_snapshot").await;
    server.await?;
    Ok(serde_json::to_value(response?.map_err(|error| anyhow::anyhow!("{error}"))?)?)
}

#[tokio::test]
async fn invocation_snapshot_preserves_all_steps_and_runtime_config() {
    let value = fetch_fixture(true).await.unwrap();
    assert_eq!(value["invocation"]["config"]["executionPlan"]["script"], serde_json::json!([["build"], ["verify"]]));
    assert_eq!(value["invocation"]["config"]["env"]["MODE"], "frozen");
    assert_eq!(value["invocation"]["artifacts"], serde_json::json!(["out.bin"]));
}

#[tokio::test]
async fn missing_invocation_snapshot_is_not_rebuilt_from_current_project() {
    let error = fetch_fixture(false).await.unwrap_err().to_string();
    assert!(error.contains("不能用当前工程配置代替历史配置"), "{error}");
}
