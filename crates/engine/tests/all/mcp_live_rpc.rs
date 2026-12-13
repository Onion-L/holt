use super::common::{Fixture, ScriptedProvider};
use holt_rpc::{memory_client, methods};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
#[ignore = "requests a GitHub device code with the build's public client ID"]
async fn github_starts_device_sign_in() {
    let fixture = Fixture::new();
    let client = memory_client(Arc::new(fixture.engine(&ScriptedProvider::new(vec![]))));
    let mut stream = client
        .subscribe(
            methods::CONNECT_MCP_PRESET,
            json!({"presetId":"github", "method":"device", "expectedInstallationId":null}),
        )
        .await
        .unwrap();
    assert_eq!(stream.recv().await.unwrap()["stage"], "checking");
    let event = stream.recv().await.unwrap();
    drop(stream);
    assert_eq!(event["stage"], "authorizing", "error: {}", event["code"]);
    assert_eq!(event["url"], "https://github.com/login/device");
    assert!(event["userCode"].as_str().is_some_and(|s| !s.is_empty()));
}
