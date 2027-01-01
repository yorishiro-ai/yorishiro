//! Worker targets: how a target is named and read back.

mod routing;

use uuid::Uuid;
use yorishiro::workers::embedding_sync::WorkerClass;
use yorishiro::workers::target::{WorkerTarget, targets_for_start};

const TENANT_A: &str = "0198f3a0-0000-7000-8000-00000000000a";

fn tenant(id: &str) -> WorkerTarget {
    WorkerTarget::Tenant(Uuid::parse_str(id).unwrap())
}

#[test]
fn worker_targets_round_trip_with_distinct_job_tags() {
    for (target, name, class, concurrency_key) in [
        (
            WorkerTarget::Shared,
            "shared".to_owned(),
            WorkerClass::Shared,
            "shared:shared".to_owned(),
        ),
        (
            WorkerTarget::Official,
            "official".to_owned(),
            WorkerClass::Official,
            "official:official".to_owned(),
        ),
        (
            tenant(TENANT_A),
            format!("tenant:{TENANT_A}"),
            WorkerClass::TenantPrivate,
            format!("tenant_private:tenant:{TENANT_A}"),
        ),
    ] {
        let tag = target.tag();
        let job_tag = target.job_tag();
        assert_eq!(tag, format!("worker-target:{name}"));
        assert_eq!(target.class(), class);
        assert_eq!(target.concurrency_key(), concurrency_key);
        assert_eq!(target.queue(), tag);
        assert_eq!(WorkerTarget::parse_tag(&tag), Ok(target));
        assert_eq!(WorkerTarget::parse_job_tag(&job_tag), Ok(target));
        assert!(WorkerTarget::parse_tag(&job_tag).is_err());
        assert!(WorkerTarget::parse_job_tag(&tag).is_err());
    }
    let target = WorkerTarget::Tenant(Uuid::now_v7());
    assert_eq!(WorkerTarget::parse_tag(&target.tag()), Ok(target));
    assert_eq!(target.queue(), target.tag());
    assert!(
        WorkerTarget::parse_job_tag("job-target:tenant:0198F3A0-0000-7000-8000-00000000000A")
            .is_err()
    );
}

/// SQLite matches a tag with `LIKE`, which ignores case and treats `_` and `%` as wildcards.
#[test]
fn a_tag_holds_no_character_sqlite_like_would_read_as_a_pattern() {
    for target in [
        WorkerTarget::Shared,
        WorkerTarget::Official,
        WorkerTarget::Tenant(Uuid::now_v7()),
    ] {
        let tag = target.tag();
        assert!(
            !tag.contains(['%', '_', '"']) && tag == tag.to_lowercase(),
            "{tag}"
        );
    }
}

#[test]
fn a_tag_that_names_no_target_is_refused() {
    let refused = [
        "",
        "shared",
        "query-embedding",
        "infer-fill",
        "worker-class:shared",
        "worker-class:tenant-private",
        "worker-target:",
        "worker-target:other",
        "worker-target:SHARED",
        "worker-target:Official",
        "worker-target:shared ",
        " worker-target:shared",
        "worker-target:shared:extra",
        "worker-target:tenant",
        "worker-target:tenant:",
        "worker-target:tenant:not-a-uuid",
        "worker-target:tenant:0198f3a0",
        "worker-target:tenant:0198F3A0-0000-7000-8000-00000000000A",
        "worker-target:tenant:0198f3a0-0000-7000-8000-00000000000A",
        "worker-target:tenant:0198f3a0000070008000000000000a",
        "worker-target:tenant:{0198f3a0-0000-7000-8000-00000000000a}",
        "worker-target:tenant:urn:uuid:0198f3a0-0000-7000-8000-00000000000a",
        "worker-target:tenant:0198f3a0-0000-7000-8000-00000000000a ",
    ];
    for tag in refused {
        let error = WorkerTarget::parse_tag(tag).expect_err(tag);
        let message = error.to_string();
        assert!(
            message.contains("invalid worker target") || tag.is_empty(),
            "{message}"
        );
        assert!(message.contains("worker-target:shared"), "{message}");
    }
}

#[test]
fn a_start_serves_each_target_it_names_once_in_the_order_given() {
    let tags = [
        WorkerTarget::Official.tag(),
        tenant(TENANT_A).tag(),
        WorkerTarget::Shared.tag(),
        WorkerTarget::Official.tag(),
    ];
    assert_eq!(
        targets_for_start(&tags),
        Ok(vec![
            WorkerTarget::Official,
            tenant(TENANT_A),
            WorkerTarget::Shared
        ])
    );
}

/// A Redis worker polls only the queues its configuration names, so a process serving a tenant's target has to list that tenant's queue.
#[test]
fn a_redis_worker_polls_the_queue_of_each_target_it_serves() {
    use loco_rs::config::{QueueConfig, RedisQueueConfig};

    let mut config = crate::sqlite_fixture_config("sqlite::memory:");
    config.queue = Some(QueueConfig::Redis(RedisQueueConfig {
        uri: "redis://localhost:6379/15".into(),
        dangerously_flush: false,
        queues: None,
        num_workers: 1,
        reaper: None,
    }));
    let served = [WorkerTarget::Shared, tenant(TENANT_A)];
    let queues: Vec<String> = served.iter().map(|target| target.queue()).collect();
    yorishiro::data::config::serve_worker_queues(&mut config, &queues);
    yorishiro::data::config::serve_worker_queues(&mut config, &queues);

    let Some(QueueConfig::Redis(redis)) = config.queue else {
        panic!("the queue stays Redis");
    };
    assert_eq!(
        redis.queues,
        Some(vec![WorkerTarget::Shared.tag(), tenant(TENANT_A).tag(),])
    );
}

/// Loco stores the class name on every queued job and finds the handler by it, so renaming a worker strands whatever is already queued.
#[test]
fn worker_class_names_are_stable() {
    use loco_rs::bgworker::BackgroundWorker;
    use yorishiro::workers::{
        embedding_sync::EmbeddingSyncWorker, query_embedding::QueryEmbeddingWorker,
        reindex::ReindexWorker,
    };

    assert_eq!(EmbeddingSyncWorker::class_name(), "EmbeddingSyncWorker");
    assert_eq!(QueryEmbeddingWorker::class_name(), "QueryEmbeddingWorker");
    assert_eq!(ReindexWorker::class_name(), "ReindexWorker");
}
