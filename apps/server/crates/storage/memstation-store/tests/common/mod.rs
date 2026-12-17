use memstation_domain::{Agent, Partition, UserRecord, personal_workspace_id};
use memstation_store::{IdentityRepository, UserRepository};

pub async fn create_scoped_user(
    store: &(impl IdentityRepository + UserRepository),
) -> (String, String, Partition) {
    let user = uuid::Uuid::new_v4().to_string();
    let ws = personal_workspace_id(&user);
    store
        .upsert_user(
            UserRecord {
                id: user.clone(),
                name: "Walker".into(),
                email: format!("{user}@example.test"),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    store
        .ensure_personal_workspace(&user, "Walker")
        .await
        .unwrap();
    let agent = store
        .create_agent(
            Agent {
                user_id: user.clone(),
                name: "Trail".into(),
                ..Default::default()
            },
            vec!["memory.read".into()],
        )
        .await
        .unwrap()
        .agent;
    let partition = store
        .create_partition(Partition {
            user_id: user.clone(),
            workspace_id: ws.clone(),
            agent_id: agent.id,
            audience_actor_ids: vec![agent.actor_id],
            ..Default::default()
        })
        .await
        .unwrap();
    (user, ws, partition)
}
