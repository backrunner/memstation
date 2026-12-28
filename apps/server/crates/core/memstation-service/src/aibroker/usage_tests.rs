use super::*;
use memstation_store::InMemoryStore;

fn access(partition: &str) -> AccessContext {
    AccessContext {
        user_id: "owner".into(),
        workspace_id: "room".into(),
        partition_id: partition.into(),
        capabilities: vec![CAPABILITY_USAGE_READ.into()],
        ..Default::default()
    }
}

async fn record(store: &InMemoryStore, id: &str, partition: &str, parts: &[&str]) {
    let call = AICall {
        id: id.into(),
        user_id: "owner".into(),
        workspace_id: "room".into(),
        partition_id: partition.into(),
        partition_ids: parts.iter().map(|p| p.to_string()).collect(),
        stage: "summary.chunk".into(),
        role: "summary".into(),
        status: "complete".into(),
        model_alias: "fixture".into(),
        input_tokens: 10,
        output_tokens: 2,
        cached_input_tokens: 4,
        cache_creation_tokens: 1,
        usage_known: true,
        usage_authority: "broker".into(),
        ..Default::default()
    };
    store.start_ai_call(call.clone()).await.unwrap();
    store.finish_ai_call(call).await.unwrap();
}

#[tokio::test]
async fn usage_report_covers_all_pages_and_preserves_input_details() {
    let store = Arc::new(InMemoryStore::new());
    let service = AiUsageService::new(store.clone(), None);
    let access = access("");
    for i in 0..205 {
        record(&store, &format!("a{i:04}"), "", &[]).await;
    }
    let q = AIUsageQuery {
        stage: "summary.chunk".into(),
        ..Default::default()
    };
    let report = service.report(&access, q.clone()).await.unwrap();
    assert_eq!(report.total_calls, 205);
    assert_eq!(report.complete_calls, 205);
    assert_eq!(report.input_tokens, 2050);
    assert_eq!(report.output_tokens, 410);
    assert_eq!(report.cached_input_tokens, 820);
    assert_eq!(report.cache_creation_tokens, 205);
    assert_eq!(report.by_stage[0].calls, 205);
    assert_eq!(report.by_model[0].input_tokens, 2050);
    let first = service.list(&access, q.clone(), "", 250).await.unwrap();
    assert_eq!(first.len(), 100);
    assert_eq!(first.last().unwrap().id, "a0099");
    let second = service
        .list(&access, q, &first.last().unwrap().id, 100)
        .await
        .unwrap();
    assert_eq!(second[0].id, "a0100");
}

#[tokio::test]
async fn usage_queries_and_reconciliation_use_the_authenticated_partition() {
    let store = Arc::new(InMemoryStore::new());
    let service = AiUsageService::new(store.clone(), None);
    record(&store, "a", "private", &["private"]).await;
    record(&store, "b", "", &["", "private"]).await;
    record(&store, "c", "", &[""]).await;
    record(&store, "d", "other", &[]).await;
    for (p, id) in [("", "c"), ("private", "a"), ("other", "d")] {
        let access = access(p);
        let page = service
            .list(&access, Default::default(), "", 1)
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, id);
        let report = service.report(&access, Default::default()).await.unwrap();
        assert_eq!(report.total_calls, 1);
        assert_eq!(service.reconcile(&access, id).await.unwrap().id, id);
        for other in ["a", "b", "c", "d"].into_iter().filter(|s| *s != id) {
            assert!(matches!(
                service.reconcile(&access, other).await,
                Err(DomainError::NotFound(_))
            ));
        }
    }
}
