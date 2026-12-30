use super::*;
use memstation_store::WorkspaceRead;
use serde_json::Value;

#[tokio::test]
async fn same_fact_key_does_not_cross_subject_or_partition() {
    check_current_head(Arc::new(InMemoryStore::new()), "traveller", "private").await;
}

pub(super) async fn check_current_head(
    store: Arc<dyn MemoryRepository>,
    owner: &str,
    private: &str,
) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../tests/eval/testdata/context_admission.json"
    ))
    .unwrap();
    let case = &fixture["workspace_expansion"];
    let ws = personal_workspace_id(owner);
    let generation = MemoryGenerationService::current_generation_id(&ws);
    let id = |label: &str| format!("{owner}-place-{label}");
    let now = chrono::Utc::now();
    for (rank, label) in [
        "previous",
        "current",
        "other_actor",
        "private",
        "other_context",
        "different_key",
    ]
    .into_iter()
    .enumerate()
    {
        let mut doc = MemoryDocument {
            user_id: owner.into(),
            workspace_id: ws.clone(),
            generation_id: generation.clone(),
            partition_id: if label == "private" {
                private.into()
            } else {
                String::new()
            },
            subject_actor_ids: if label == "other_actor" {
                vec!["guest".into()]
            } else {
                Vec::new()
            },
            id: id(label),
            node_id: format!("node:{}", id(label)),
            conversation_id: id("visit"),
            memory_type: MemoryType::Fact,
            content: case[label].as_str().unwrap().into(),
            status: "active".into(),
            importance: 1.0,
            decay_factor: 1.0,
            revision: 1,
            created_at: now,
            updated_at: now,
            activity_at: Some(now),
            ..Default::default()
        };
        let key = if label == "different_key" {
            "similar_key"
        } else {
            "key"
        };
        doc.metadata.insert("fact_key".into(), case[key].clone());
        if label == "other_context" {
            doc.metadata
                .insert("applicability".into(), json!({"trip":"other"}));
        }
        doc.metadata.insert("revision_seq".into(), json!(rank + 1));
        if label == "previous" {
            doc.metadata.insert("is_superseded".into(), json!(true));
            doc.metadata
                .insert("superseded_by_id".into(), json!(id("current")));
        }
        store.store_document(doc).await.unwrap();
    }
    let lineage = store
        .list_fact_lineage(owner, &generation, &id("previous"))
        .await
        .unwrap();
    assert_eq!(lineage.current_head_id, id("current"));
    assert_eq!(json!(lineage.revision_depth), case["depth"]);
    let request = SearchInput {
        user_id: owner.into(),
        workspace_id: ws,
        generation_id: generation,
        query: case["query"].as_str().unwrap().into(),
        top_n: 8,
        ..Default::default()
    };
    let scope = WorkspaceRead::from_search(&request).unwrap();
    let group = &lineage.lineage_group_id;
    let visit = id("visit");
    let heads = store
        .load_workspace_fact_heads(scope, &[group, group])
        .await
        .unwrap();
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].node_id, format!("node:{}", id("current")));
    assert_eq!(heads[0].lineage, lineage);
    let companions = store
        .load_workspace_conversations(scope, &[&visit, &visit], true)
        .await
        .unwrap();
    assert_eq!(companions.len(), 5);
    assert!(companions.iter().all(|doc| scope.allows(doc)));
    assert!(
        companions
            .windows(2)
            .all(|pair| (pair[0].created_at, &pair[0].id) <= (pair[1].created_at, &pair[1].id))
    );
    for absent in [
        SearchInput {
            user_id: id("absent-owner"),
            ..request.clone()
        },
        SearchInput {
            workspace_id: id("absent-workspace"),
            ..request.clone()
        },
        SearchInput {
            generation_id: id("absent-generation"),
            ..request.clone()
        },
    ] {
        let scope = WorkspaceRead::from_search(&absent).unwrap();
        assert!(
            store
                .load_workspace_fact_heads(scope, &[group])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .load_workspace_conversations(scope, &[&visit], true)
                .await
                .unwrap()
                .is_empty()
        );
    }
    let answer = MemoryEngine::new(store, None, None)
        .search(request)
        .await
        .unwrap();
    let ids: Vec<_> = answer.memories.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, [id("current")]);
    assert_eq!(
        answer.memories[0].metadata["supersession_canonicalized"],
        json!(true)
    );
    assert_eq!(answer.memories[0].lineage.as_ref(), Some(&lineage));
}

#[test]
fn expansion_rejects_unresolved_identity() {
    let request = input();
    for incomplete in [
        SearchInput {
            user_id: " ".into(),
            ..request.clone()
        },
        SearchInput {
            workspace_id: String::new(),
            ..request.clone()
        },
        SearchInput {
            generation_id: String::new(),
            ..request
        },
    ] {
        assert!(matches!(
            WorkspaceRead::from_search(&incomplete),
            Err(memstation_domain::DomainError::AccessDenied)
        ));
    }
}
