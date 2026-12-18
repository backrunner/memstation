use super::*;
use memstation_store::InMemoryStore;
use serde_json::json;

#[tokio::test]
async fn revalidate_the_leading_summary_before_keeping_its_dependent() {
    let input = SearchInput {
        user_id: "gardener".into(),
        workspace_id: "field".into(),
        generation_id: "season".into(),
        ..Default::default()
    };
    let doc = |id: &str, memory_type| MemoryDocument {
        user_id: input.user_id.clone(),
        workspace_id: input.workspace_id.clone(),
        generation_id: input.generation_id.clone(),
        conversation_id: "garden".into(),
        id: id.into(),
        node_id: id.into(),
        content: id.into(),
        revision: 1,
        memory_type,
        ..Default::default()
    };
    let summary = doc("overview", MemoryType::Summary);
    let mut dependent = doc("valve", MemoryType::Fact);
    dependent.metadata.insert(
        "summary_support".into(),
        json!({"node_id": "overview", "method": "conversation", "weight":0.62}),
    );
    let original = vec![
        summary,
        doc("other", MemoryType::Summary),
        dependent,
        doc("unrelated", MemoryType::Fact),
    ];
    for change in [
        "unchanged",
        "revision",
        "body",
        "private",
        "missing",
        "new generation",
        "new conflict",
    ] {
        let repo = Arc::new(InMemoryStore::new());
        let service = MemoryService::new(
            Arc::new(MemoryEngine::new(repo.clone(), None, None)),
            repo.clone(),
        );
        for mut current in original.clone() {
            if current.id == "overview" {
                match change {
                    "revision" => current.revision += 1,
                    "body" => current.content.push_str(" revised"),
                    "private" => current.partition_id = "private".into(),
                    "missing" => continue,
                    "new generation" => current.generation_id = "winter".into(),
                    _ => {}
                }
            }
            repo.store_document(current).await.unwrap();
        }
        if change == "new conflict" {
            repo.link_documents(MemoryRelation {
                user_id: input.user_id.clone(),
                workspace_id: input.workspace_id.clone(),
                generation_id: input.generation_id.clone(),
                src_node_id: "valve".into(),
                dst_node_id: "overview".into(),
                relation_type: "contradicts".into(),
                weight: 1.0,
                ..Default::default()
            })
            .await
            .unwrap();
        }
        let mut result = SearchResult {
            memories: original.clone(),
            ..Default::default()
        };
        service
            .filter_live_search(&input, &mut result)
            .await
            .unwrap();
        let ids: Vec<_> = result.memories.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids.len(), result.total);
        if change == "unchanged" {
            assert_eq!(ids, ["overview", "other", "valve", "unrelated"]);
        } else if change == "new conflict" {
            assert_eq!(ids, ["overview", "other", "unrelated"]);
        } else {
            assert_eq!(ids, ["other", "unrelated"], "{change}");
        }
    }
}
