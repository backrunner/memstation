use super::*;

fn task() -> TaskMessage {
    TaskMessage {
        task_type: "delivery.test".into(),
        queue: QUEUE_DEFAULT.into(),
        unique_key: "delivery".into(),
        payload: HashMap::new(),
    }
}

async fn verify_deliveries(queue: &dyn QueueBackend) {
    let (a, b) = tokio::join!(queue.enqueue(task()), queue.enqueue(task()));
    assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
    let first = queue.dequeue_next(&[]).await.unwrap().unwrap();
    queue.renew(&first).await.unwrap();
    let retry = queue.nack_with_retry(&first, "retry", false).await.unwrap();
    assert_eq!(retry.state, STATE_RETRY);
    let now = retry.next_process_at.unwrap() + chrono::Duration::seconds(1);
    let (a, b) = tokio::join!(
        queue.move_due_retries(now),
        queue.run_task(&first.queue, &first.id)
    );
    assert_eq!(a.unwrap() + usize::from(b.unwrap()), 1);
    let second = queue.dequeue_next(&[]).await.unwrap().unwrap();
    assert_eq!(second.id, first.id);
    assert!(queue.dequeue_next(&[]).await.unwrap().is_none());
    assert!(queue.ack(&first).await.is_err());
    assert!(queue.renew(&first).await.is_err());
    assert!(queue.nack_with_retry(&first, "late", true).await.is_err());
    let archived = queue
        .nack_with_retry(&second, "permanent", true)
        .await
        .unwrap();
    assert_eq!(archived.state, STATE_ARCHIVED);
    assert!(queue.enqueue(task()).await.unwrap().is_some());
    assert!(!queue.run_task(&first.queue, &first.id).await.unwrap());
    let other = queue.dequeue_next(&[]).await.unwrap().unwrap();
    queue.ack(&other).await.unwrap();
    assert!(queue.run_task(&first.queue, &first.id).await.unwrap());
    let third = queue.dequeue_next(&[]).await.unwrap().unwrap();
    queue.ack(&third).await.unwrap();
    assert!(queue.ack(&third).await.is_err());
    assert_eq!(queue.queue_info(QUEUE_DEFAULT).await.unwrap().size, 0);
}

#[tokio::test]
async fn in_memory_delivery_ownership() {
    verify_deliveries(&InMemoryQueue::new()).await;
}

#[tokio::test]
#[ignore = "requires disposable Redis via MEMSTATION_TEST_REDIS_URL"]
async fn redis_delivery_recovery() {
    let cfg = QueueConfig {
        key_prefix: format!("test:{}", Uuid::new_v4()),
        ..Default::default()
    };
    let url = std::env::var("MEMSTATION_TEST_REDIS_URL").unwrap();
    let queue = RedisQueue::connect(&url, cfg.clone()).await.unwrap();
    let mut conn = queue.connection().await.unwrap();
    let stream = queue.stream_key(QUEUE_DEFAULT);
    // Simulate a failed publish. Retrying must not hit a leftover dedup lock.
    redis::cmd("SET")
        .arg(&stream)
        .arg("wrong type")
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    assert!(queue.enqueue(task()).await.is_err());
    redis::cmd("DEL")
        .arg(&stream)
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    verify_deliveries(&queue).await;

    queue.enqueue(task()).await.unwrap();
    let lost = queue.dequeue_next(&[]).await.unwrap().unwrap();
    let restarted = RedisQueue::connect(
        &url,
        QueueConfig {
            consumer_id: Uuid::new_v4().to_string(),
            ..cfg
        },
    )
    .await
    .unwrap();
    let now = Utc::now();
    let stale = now.timestamp_millis() - 121_000;
    let active = queue.state_zset_key(QUEUE_DEFAULT, STATE_ACTIVE);
    redis::cmd("ZADD")
        .arg(&active)
        .arg(stale)
        .arg(&lost.id)
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    queue.renew(&lost).await.unwrap();
    let expired = queue.failed_delivery(&lost, "expired", false);
    assert!(!restarted.settle(&expired, Some(stale)).await.unwrap());
    redis::cmd("ZADD")
        .arg(&active)
        .arg(stale)
        .arg(&lost.id)
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    restarted.move_due_retries(now).await.unwrap();
    assert_eq!(restarted.queue_info(QUEUE_DEFAULT).await.unwrap().retry, 1);
    assert_eq!(
        restarted
            .move_due_retries(now + chrono::Duration::seconds(10))
            .await
            .unwrap(),
        1
    );
    let fresh = restarted.dequeue_next(&[]).await.unwrap().unwrap();
    assert_eq!(fresh.id, lost.id);
    assert_eq!(fresh.retried, 1);
    assert!(queue.ack(&lost).await.is_err());
    // Simulate an expired uniqueness TTL and a new owner.
    redis::cmd("DEL")
        .arg(queue.unique_key(&fresh.unique_key))
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    assert!(queue.enqueue(task()).await.unwrap().is_some());
    restarted.ack(&fresh).await.unwrap();
    assert!(queue.enqueue(task()).await.unwrap().is_none());
    queue
        .ack(&queue.dequeue_next(&[]).await.unwrap().unwrap())
        .await
        .unwrap();
    assert_eq!(
        redis::cmd("XLEN")
            .arg(&stream)
            .query_async::<i64>(&mut conn)
            .await
            .unwrap(),
        0
    );
}
