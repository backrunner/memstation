use super::*;
use crate::aibroker::AiBrokerConfig;
use memstation_domain::EmbeddingIdentity;
use memstation_store::{AICallRepository, InMemoryStore};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn scope(workspace: &str) -> BrokerScope {
    BrokerScope {
        user_id: "owner".into(),
        workspace_id: workspace.into(),
        generation_id: "g1".into(),
        job_id: "work".into(),
        partition_id: String::new(),
        attempt: 2,
        embedding_version: 1,
    }
}

fn config(base_url: String) -> AiBrokerConfig {
    AiBrokerConfig {
        strategy: "generative".into(),
        base_url,
        credential: "local-service-fixture".into(),
        roles: ["summary", "analysis", "embedding", "rerank"]
            .map(|r| (r.to_owned(), format!("memory.{r}")))
            .into(),
        embedding: EmbeddingIdentity {
            model_version: "fixture-v1".into(),
            fingerprint: "fixture-v1:3".into(),
            dimensions: 3,
        },
        timeout: Duration::from_secs(3),
    }
}

#[tokio::test]
async fn concurrent_calls_have_independent_scopes_and_no_implicit_user() {
    assert!(BrokerScope::current("owner").is_err());
    async fn check(ws: &str) {
        scope(ws)
            .run(async {
                tokio::task::yield_now().await;
                assert_eq!(BrokerScope::current("owner").unwrap().workspace_id, ws);
                assert!(BrokerScope::current("other").is_err());
            })
            .await;
    }
    tokio::join!(check("one"), check("two"));
    assert!(BrokerScope::current("owner").is_err());
}

#[tokio::test]
async fn embedding_generation_rejects_model_drift_and_does_not_overwrite_profile() {
    let store = Arc::new(InMemoryStore::new());
    let mut cfg = config("http://127.0.0.1:1/v1".into());
    let first = AiBrokerClient::new(cfg.clone(), store.clone()).unwrap();
    let a = scope("one");
    first.pin_index(&a).await.unwrap();
    cfg.embedding.fingerprint = "other:3".into();
    let other = AiBrokerClient::new(cfg, store.clone()).unwrap();
    assert!(other.pin_index(&a).await.is_err());
    let mut profile = store
        .get_embedding_profile("owner", "one", "g1", 1)
        .await
        .unwrap()
        .unwrap();
    profile.dimensions += 1;
    assert!(store.upsert_embedding_profile(profile).await.is_err());
    first.pin_index(&a).await.unwrap();
    other.pin_index(&scope("two")).await.unwrap();
}

#[tokio::test]
async fn reconciliation_checks_identity_headers_and_cannot_invent_usage() {
    let store = Arc::new(InMemoryStore::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = config(format!("http://{}/v1", listener.local_addr().unwrap()));
    let client = AiBrokerClient::new(cfg, store.clone()).unwrap();
    let id = Uuid::new_v4().to_string();
    let call = AICall {
        id: id.clone(),
        trace_id: Uuid::new_v4().simple().to_string(),
        user_id: "owner".into(),
        workspace_id: "one".into(),
        job_id: "work".into(),
        attempt: 2,
        role: "embedding".into(),
        usage_authority: "broker".into(),
        status: "unknown".into(),
        ..Default::default()
    };
    store.start_ai_call(call.clone()).await.unwrap();
    store.finish_ai_call(call.clone()).await.unwrap();
    let task = tokio::spawn(async move {
        for (ws, fingerprint, usage) in [
            ("two", "fixture-v1:3", "u"),
            ("one", "changed", "u"),
            ("one", "fixture-v1:3", "wrong"),
            ("one", "fixture-v1:3", "u"),
        ] {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            while !buf.windows(4).any(|s| s == b"\r\n\r\n") {
                assert!(conn.read_buf(&mut buf).await.unwrap() > 0 && buf.len() < 16384);
            }
            let req = String::from_utf8(buf).unwrap().to_lowercase();
            assert!(req.starts_with(&format!("get /v1/memory/calls/{id} http/1.1")));
            for header in [
                "x-memstation-internal-call: memory-broker-v1",
                "x-memstation-role: embedding",
                "x-memstation-workspace: one",
                "x-memstation-job: work",
                "x-memstation-attempt: 2",
                "traceparent: 00-",
            ] {
                assert!(req.contains(header));
            }
            let body=json!({"workspace_id":ws,"call_id":id,"status":"complete","role":"embedding",
                "model_version":"fixture-v1","request_id":"r","usage_id":usage,"input_tokens":12,"output_tokens":0,"cached_input_tokens":2}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nX-MemStation-Broker-Version: 1\r\nX-MemStation-Call-Id: {id}\r\nX-MemStation-Usage-Id: u\r\nX-MemStation-Request-Id: r\r\nX-MemStation-Model-Version: fixture-v1\r\nX-MemStation-Embedding-Fingerprint: {fingerprint}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    for _ in 0..3 {
        assert!(client.reconcile_call(call.clone()).await.is_err());
        let stored = store
            .get_ai_call("owner", "one", &call.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "unknown");
        assert!(!stored.usage_known);
    }
    let actual = client.reconcile_call(call).await.unwrap();
    assert_eq!(actual.status, "complete");
    assert_eq!(actual.broker_usage_id, "u");
    assert_eq!((actual.input_tokens, actual.cached_input_tokens), (12, 2));
    task.await.unwrap();
}
