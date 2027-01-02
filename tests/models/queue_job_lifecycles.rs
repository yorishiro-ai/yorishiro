use chrono::TimeZone;
use chrono::Utc;
use sea_orm::{ColumnTrait, Database, EntityTrait, QueryFilter};
use yorishiro::models::_entities::queue_job_lifecycles::Entity;

use yorishiro::models::queue_job_lifecycles::{
    Admission, Enqueue, LifecycleStatus, lease_duration,
};

async fn enqueue(
    db: &sea_orm::DatabaseConnection,
    id: uuid::Uuid,
    limit: Option<i32>,
    concurrency_key: &str,
) {
    Entity::record_enqueue(
        db,
        Enqueue {
            id,
            job_name: "test",
            worker_class: yorishiro::workers::embedding_sync::WorkerClass::Shared,
            workspace_id: None,
            plan: None,
            concurrency_key: Some(concurrency_key),
            concurrency_limit: limit,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn admission_is_attempt_fenced_and_heartbeat_is_deterministic() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let concurrency_key = uuid::Uuid::now_v7().to_string();
        let db = ctx.db.clone();
        let id = uuid::Uuid::now_v7();
        enqueue(&db, id, None, &concurrency_key).await;
        let now = Utc.timestamp_opt(3_000, 0).single().unwrap().fixed_offset();
        assert_eq!(
            Entity::start_at(&db, id, now).await.unwrap(),
            Admission::Started { attempt: 1 }
        );
        assert!(matches!(
            Entity::start_at(&db, id, now).await.unwrap(),
            Admission::Duplicate { .. }
        ));
        assert!(Entity::renew_at(&db, id, 1, now).await.unwrap());
        let row = Entity::find_by_id(id).one(&db).await.unwrap().unwrap();
        assert_eq!(row.lease_until, Some(now + lease_duration()));
        assert!(!Entity::renew_at(&db, id, 2, now).await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn expired_attempt_recovers_and_stale_completion_is_rejected() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let concurrency_key = uuid::Uuid::now_v7().to_string();
        let db = ctx.db.clone();
        let id = uuid::Uuid::now_v7();
        enqueue(&db, id, None, &concurrency_key).await;
        let queued = Entity::find_by_id(id).one(&db).await.unwrap().unwrap();
        assert_eq!(queued.first_admitted_at, None);
        let first = queued.enqueue_at + chrono::Duration::seconds(3);
        assert_eq!(
            Entity::start_at(&db, id, first).await.unwrap(),
            Admission::Started { attempt: 1 }
        );
        let second = first + lease_duration() + chrono::Duration::seconds(1);
        assert_eq!(
            Entity::start_at(&db, id, second).await.unwrap(),
            Admission::Recovered { attempt: 2 }
        );
        let recovered = Entity::find_by_id(id).one(&db).await.unwrap().unwrap();
        assert_eq!(recovered.first_admitted_at, Some(first));
        assert_eq!(recovered.admitted_at, Some(second));
        assert!(
            Entity::finish(&db, id, Some(1), LifecycleStatus::Completed, None)
                .await
                .is_err()
        );
        assert!(
            Entity::finish(&db, id, Some(2), LifecycleStatus::Completed, None)
                .await
                .is_ok()
        );
    })
    .await;
}

#[tokio::test]
async fn concurrent_admission_allows_one_attempt() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let concurrency_key = uuid::Uuid::now_v7().to_string();
        let first = ctx.db.clone();
        let second = Database::connect(&ctx.config.database.uri).await.unwrap();
        let id = uuid::Uuid::now_v7();
        enqueue(&first, id, None, &concurrency_key).await;
        let now = Utc.timestamp_opt(5_000, 0).single().unwrap().fixed_offset();
        let (left, right) = tokio::join!(
            Entity::start_at(&first, id, now),
            Entity::start_at(&second, id, now)
        );
        second.close().await.unwrap();
        let admissions = [left.unwrap(), right.unwrap()];
        let started = admissions
            .iter()
            .filter(|a| matches!(a, Admission::Started { .. } | Admission::Recovered { .. }))
            .count();
        assert_eq!(started, 1);
    })
    .await;
}

#[tokio::test]
async fn a_job_that_used_every_attempt_stays_failed() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let db = ctx.db.clone();
        let id = uuid::Uuid::now_v7();
        enqueue(&db, id, None, &uuid::Uuid::now_v7().to_string()).await;
        let mut now = Utc.timestamp_opt(5_000, 0).single().unwrap().fixed_offset();
        for attempt in 1..=yorishiro::models::queue_job_lifecycles::MAX_ATTEMPTS {
            let admission = Entity::start_at(&db, id, now).await.unwrap();
            assert!(
                matches!(admission, Admission::Started { attempt: n } | Admission::Recovered { attempt: n } if n == attempt),
                "{admission:?}"
            );
            now += lease_duration() + chrono::Duration::seconds(1);
        }
        assert_eq!(Entity::start_at(&db, id, now).await.unwrap(), Admission::Terminal);
        let row = Entity::find_by_id(id).one(&db).await.unwrap().unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(row.error.as_deref(), Some("attempt limit reached"));
    })
    .await;
}

#[tokio::test]
async fn cancelled_and_refused_jobs_reach_the_trail_with_their_attempt() {
    use yorishiro::models::_entities::api_events;
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let db = ctx.db.clone();
        for (status, outcome) in [
            (LifecycleStatus::Cancelled, "cancelled"),
            (LifecycleStatus::Unavailable, "unavailable"),
            (LifecycleStatus::Failed, "failed"),
        ] {
            let id = uuid::Uuid::now_v7();
            enqueue(&db, id, None, &uuid::Uuid::now_v7().to_string()).await;
            let now = Utc.timestamp_opt(7_000, 0).single().unwrap().fixed_offset();
            Entity::start_at(&db, id, now).await.unwrap();
            Entity::finish(&db, id, Some(1), status, Some("stopped"))
                .await
                .unwrap();
            let row = api_events::Entity::find()
                .filter(api_events::Column::JobId.eq(id))
                .filter(api_events::Column::Phase.eq("completed"))
                .one(&db)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("no trail row for {outcome}"));
            assert_eq!(row.outcome.as_deref(), Some(outcome));
            assert_eq!(row.attempt, Some(1));
            assert_eq!(row.identity_type, "service");
        }
    })
    .await;
}

#[tokio::test]
async fn every_started_attempt_leaves_a_row_in_the_trail() {
    use sea_orm::QueryOrder;
    use yorishiro::models::_entities::api_events;
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let db = ctx.db.clone();
        let id = uuid::Uuid::now_v7();
        enqueue(&db, id, None, &uuid::Uuid::now_v7().to_string()).await;
        let first = Utc.timestamp_opt(8_000, 0).single().unwrap().fixed_offset();
        Entity::start_at(&db, id, first).await.unwrap();
        Entity::start_at(
            &db,
            id,
            first + lease_duration() + chrono::Duration::seconds(1),
        )
        .await
        .unwrap();
        let rows = api_events::Entity::find()
            .filter(api_events::Column::JobId.eq(id))
            .order_by_asc(api_events::Column::Id)
            .all(&db)
            .await
            .unwrap();
        let attempts: Vec<_> = rows
            .iter()
            .map(|row| (row.phase.as_str(), row.attempt, row.outcome.clone()))
            .collect();
        assert_eq!(
            attempts,
            [("started", Some(1), None), ("started", Some(2), None)]
        );
    })
    .await;
}

/// A retry whose delivery fails admission has only the relay to move it, although the job was admitted before.
#[tokio::test]
async fn an_admitted_job_waiting_to_retry_is_checked_for_a_failed_delivery() {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;

    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let db = ctx.db.clone();
        let id = uuid::Uuid::now_v7();
        yorishiro::models::queue_job_dispatch_outbox::record_in_transaction(
            &db,
            Enqueue {
                id,
                job_name: "test",
                worker_class: yorishiro::workers::embedding_sync::WorkerClass::Shared,
                workspace_id: None,
                plan: None,
                concurrency_key: None,
                concurrency_limit: None,
            },
            serde_json::json!({}),
            "test".into(),
            None,
            None,
        )
        .await
        .unwrap();
        let now = Utc::now().fixed_offset();
        Entity::start_at(&db, id, now).await.unwrap();
        Entity::finish(&db, id, Some(1), LifecycleStatus::Retrying, None)
            .await
            .unwrap();
        let mut job = Entity::find_by_id(id)
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        job.provider_job_id = Set(Some("provider".into()));
        job.update(&db).await.unwrap();
        let mut delivery = outbox::Entity::find_by_id(id)
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        delivery.published_at = Set(Some(now));
        delivery.update(&db).await.unwrap();

        let later = now + chrono::Duration::minutes(1);
        assert_eq!(
            Entity::orphaned_deliveries(&db, later, 10).await.unwrap(),
            [(id, "provider".to_owned())]
        );
    })
    .await;
}
