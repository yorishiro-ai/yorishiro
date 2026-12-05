use chrono::{DateTime, FixedOffset, TimeDelta};
use sea_orm::{DatabaseConnection, EntityTrait};
use uuid::Uuid;
use yorishiro::edition::ee::models::{compute_chunks as chunks, compute_nodes as nodes};
use yorishiro::models::{access_keys::AuthContext, queue_job_lifecycles as jobs, tenancy};
use yorishiro::workers::embedding_sync::WorkerClass;
use yorishiro::workers::target::WorkerTarget;
use yorishiro::{App, YorishiroError};

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

const VERSION: &str = "model-v1";

#[derive(serde::Serialize, serde::Deserialize)]
struct QueuedFallback {
    chunk_id: Uuid,
}

struct FixtureFallbackWorker {
    ctx: loco_rs::app::AppContext,
    actor: AuthContext,
}

#[loco_rs::prelude::async_trait]
impl loco_rs::bgworker::BackgroundWorker<QueuedFallback> for FixtureFallbackWorker {
    fn build(_: &loco_rs::app::AppContext) -> Self {
        panic!("fixture worker requires an explicit actor")
    }

    async fn perform(&self, args: QueuedFallback) -> loco_rs::Result<()> {
        chunks::try_fallback_at(
            &self.ctx,
            &self.actor,
            args.chunk_id,
            now(),
            async |_, _| Ok(()),
        )
        .await?;
        Ok(())
    }
}

#[tokio::test]
async fn queued_fallback_waits_for_the_tenant_private_worker() {
    use std::time::Duration;

    use futures::FutureExt;
    use loco_rs::app::Hooks;
    use loco_rs::bgworker::{BackgroundWorker, Job, JobStatus};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let owner = actor(&ctx.db, &tenant, tenant.owner_id).await;
        let job = parent(&ctx.db, &owner).await;
        let id = chunks::issue(&ctx.db, &owner, job, split(0)).await.unwrap();
        let tenant_target = WorkerTarget::Tenant(tenant.tenant_id);
        let queue = ctx.queue_provider.as_ref().unwrap();
        let enqueue = async |target: WorkerTarget| {
            queue
                .enqueue(
                    FixtureFallbackWorker::class_name(),
                    Some(target.queue()),
                    serde_json::to_value(QueuedFallback { chunk_id: id }).unwrap(),
                    Some(vec![target.tag()]),
                    None,
                )
                .await
                .unwrap()
                .unwrap()
        };
        let pending = enqueue(tenant_target).await;
        let sentinel = enqueue(WorkerTarget::Shared).await;
        let directory = tempfile::tempdir().unwrap();

        for (target, completed) in [
            (WorkerTarget::Shared, sentinel),
            (tenant_target, pending.clone()),
        ] {
            let mut worker_ctx = ctx.clone();
            let consumer = crate::requests::jobs::target_queue(&mut worker_ctx, target).await;
            consumer
                .register(FixtureFallbackWorker {
                    ctx: worker_ctx.clone(),
                    actor: owner.clone(),
                })
                .await
                .unwrap();
            let running = consumer.clone();
            let worker = tokio::spawn(async move { running.run(vec![target.tag()]).await });
            let outcome = std::panic::AssertUnwindSafe(crate::requests::jobs::try_wait_until(
                Duration::from_secs(10),
                || async {
                    let dump = consumer.dump(directory.path(), None, None).await.unwrap();
                    let jobs: Vec<Job> =
                        serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                    if !jobs
                        .iter()
                        .any(|job| job.id == completed && job.status == JobStatus::Completed)
                    {
                        return None;
                    }
                    if target == WorkerTarget::Shared {
                        assert!(
                            jobs.iter()
                                .any(|job| job.id == pending && job.status == JobStatus::Queued)
                        );
                    }
                    Some(())
                },
            ))
            .catch_unwind()
            .await;
            App::on_shutdown(&worker_ctx).await;
            consumer.shutdown().unwrap();
            let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
            consumer.close().await.unwrap();
            match outcome {
                Ok(result) => result.expect("fixture worker processes its own queue"),
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();
            assert_eq!(
                saved(&ctx.db, id).await.completed_at.is_some(),
                target == tenant_target
            );
        }
    })
    .await;
}

#[tokio::test]
async fn node_and_chunk_ownership_do_not_cross_tenants() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let a = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let b = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &a, a.owner_id).await;
        let other = actor(db, &b, b.owner_id).await;
        let member_id =
            crate::requests::fixtures::create_iam_administrator(&ctx, a.tenant_id).await;
        let same_tenant = actor(db, &a, member_id).await;
        let job = parent(db, &owner).await;
        let id = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        let before = saved(db, id).await;
        for caller in [&same_tenant, &other] {
            assert!(matches!(
                nodes::stop(db, caller, (&node).into()).await,
                Err(YorishiroError::NotFound { .. })
            ));
            assert!(matches!(
                chunks::claim_at(db, caller, (&node).into(), id, now()).await,
                Err(YorishiroError::NotFound { .. })
            ));
        }
        let other_node = nodes::register_at(db, &other, VERSION, 1, now())
            .await
            .unwrap();
        assert!(matches!(
            chunks::claim_at(db, &other, (&other_node).into(), id, now()).await,
            Err(YorishiroError::NotFound { .. })
        ));
        assert!(matches!(
            chunks::issue(db, &other, job, split(0)).await,
            Err(YorishiroError::NotFound { .. })
        ));
        assert_eq!(saved(db, id).await, before);
        assert_eq!(
            yorishiro::models::compute_nodes::Entity::find_by_id(node.id)
                .one(db)
                .await
                .unwrap(),
            Some(node)
        );
    })
    .await;
}

async fn actor(db: &DatabaseConnection, tenant: &TestTenant, user_id: Uuid) -> AuthContext {
    let (key, _) = tenancy::issue_login_key(db, user_id, None, Some(tenant.tenant_id))
        .await
        .unwrap();
    AuthContext {
        access_key_id: key.id,
        tenant_id: tenant.tenant_id,
        workspace_id: Some(tenant.workspace_id),
        user_id: Some(user_id),
    }
}

async fn parent(db: &DatabaseConnection, actor: &AuthContext) -> Uuid {
    parent_named(db, actor, "compute-fixture").await
}

async fn parent_named(db: &DatabaseConnection, actor: &AuthContext, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    jobs::Entity::record_enqueue(
        db,
        jobs::Enqueue {
            id,
            job_name: name,
            worker_class: WorkerClass::Shared,
            workspace_id: actor.workspace_id,
            plan: None,
            concurrency_key: None,
            concurrency_limit: None,
        },
    )
    .await
    .unwrap();
    id
}

fn split(order: i32) -> chunks::ChunkSpec<'static> {
    let start = i64::from(order) * 10;
    chunks::ChunkSpec {
        order,
        split_count: 4,
        model_version: VERSION,
        range: start..start + 10,
    }
}

fn now() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-12-04T00:00:00Z").unwrap()
}

async fn saved(db: &DatabaseConnection, id: Uuid) -> yorishiro::models::compute_chunks::Model {
    yorishiro::models::compute_chunks::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn verified_completion_applies_once_and_rolls_back_a_failed_write() {
    use sea_orm::{ActiveModelTrait, Set};
    use yorishiro::models::_entities::job_results;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let id = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        let session = (&node).into();
        let claim = chunks::claim_at(db, &owner, session, id, now())
            .await
            .unwrap()
            .unwrap();
        let submit = async |vector: &[f32], fail_after_write: bool| {
            chunks::complete_verified_at(
                db,
                &owner,
                session,
                chunks::SubmittedEmbedding {
                    chunk_id: id,
                    attempt: claim.attempt,
                    vector,
                },
                now(),
                async |_, chunk| {
                    assert_eq!(chunk.model_version, VERSION);
                    assert_eq!(chunk.split, claim.split);
                    let end = i16::try_from(chunk.split["end"].as_i64().unwrap()).unwrap();
                    Ok(vec![f32::from(end) / 10.0, f32::from(end) / 5.0])
                },
                async |txn, chunk, verified| {
                    job_results::ActiveModel {
                        id: Set(chunk.id),
                        tenant_id: Set(chunk.tenant_id),
                        workspace_id: Set(chunk.workspace_id),
                        action: Set("background_job_completed".into()),
                        detail: Set(serde_json::json!(verified)),
                        ..Default::default()
                    }
                    .insert(txn)
                    .await
                    .map_err(|error| YorishiroError::Internal(error.into()))?;
                    if fail_after_write {
                        return Err(YorishiroError::Conflict {
                            message: "fixture write failed".into(),
                        });
                    }
                    Ok(())
                },
            )
            .await
        };
        for vector in [&[1.0, 3.0][..], &[1.0], &[f32::NAN, 2.0]] {
            assert!(matches!(
                submit(vector, false).await,
                Err(YorishiroError::ValidationFailed { .. })
            ));
        }
        assert!(matches!(
            submit(&[1.0, 2.0], true).await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert!(saved(db, id).await.completed_at.is_none());
        assert!(
            job_results::Entity::find_by_id(id)
                .one(db)
                .await
                .unwrap()
                .is_none()
        );
        let (left, right) = tokio::join!(submit(&[1.0, 2.0], false), submit(&[1.0, 2.0], false));
        assert_ne!(left.unwrap(), right.unwrap());
        assert_eq!(saved(db, id).await.completed_at, Some(now()));
        let result = job_results::Entity::find_by_id(id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.detail, serde_json::json!([1.0, 2.0]));
    })
    .await;
}

#[tokio::test]
async fn only_the_tenant_worker_can_take_fallback_when_no_contributed_node_can() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let first = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let second = chunks::issue(db, &owner, job, split(1)).await.unwrap();
        let target = WorkerTarget::Tenant(tenant.tenant_id);
        let original = saved(db, first).await;
        let refuse = async |worker_ctx: &loco_rs::app::AppContext, id| {
            assert!(
                !chunks::try_fallback_at(worker_ctx, &owner, id, now(), async |_, _| {
                    panic!("ineligible fallback executed")
                })
                .await
                .unwrap()
            );
        };
        let mut worker_ctx = ctx.clone();
        refuse(&ctx, first).await;
        for tag in [
            WorkerTarget::Shared.tag(),
            WorkerTarget::Official.tag(),
            WorkerTarget::Tenant(Uuid::now_v7()).tag(),
            target.job_tag(),
        ] {
            yorishiro::workers::start::configure(
                &mut worker_ctx.config,
                &loco_rs::boot::StartMode::WorkerOnly { tags: vec![tag] },
            )
            .unwrap();
            refuse(&worker_ctx, first).await;
        }
        yorishiro::workers::start::configure(
            &mut worker_ctx.config,
            &loco_rs::boot::StartMode::WorkerOnly {
                tags: vec![target.tag()],
            },
        )
        .unwrap();
        assert_eq!(saved(db, first).await, original);

        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        refuse(&worker_ctx, first).await;
        let session = (&node).into();
        let claim = chunks::claim_at(db, &owner, session, first, now())
            .await
            .unwrap()
            .unwrap();
        refuse(&worker_ctx, first).await;

        let execute = async || {
            chunks::try_fallback_at(&worker_ctx, &owner, second, now(), async |_, chunk| {
                assert_eq!(chunk.id, second);
                assert_eq!(chunk.model_version, VERSION);
                Ok(())
            })
            .await
        };
        let (left, right) = tokio::join!(execute(), execute());
        assert_ne!(left.unwrap(), right.unwrap());
        assert_eq!(saved(db, second).await.completed_at, Some(now()));
        assert!(
            chunks::complete_at(db, &owner, session, first, claim.attempt, now())
                .await
                .unwrap()
        );
        assert!(
            chunks::claim_at(db, &owner, session, second, now())
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
async fn reindex_chunks_cover_the_entities_in_id_order_and_stay_stable() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        assert_eq!(
            chunks::issue_reindex(db, &owner, job, VERSION, 0, 2)
                .await
                .unwrap(),
            Vec::<Uuid>::new()
        );
        crate::requests::fixtures::rest_create_entity(&request, &tenant).await;
        for _ in 0..4 {
            request
                .post("/api/entities")
                .add_header("Authorization", format!("Bearer {}", tenant.api_key))
                .json(&serde_json::json!({
                    "schema_name": "note", "entity_type": "note", "data": {"title": "more"}
                }))
                .await
                .assert_status(axum::http::StatusCode::CREATED);
        }
        let mut expected: Vec<Uuid> = yorishiro::models::_entities::entity_entities::Entity::find()
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|entity| entity.id)
            .collect();
        expected.sort();
        assert_eq!(expected.len(), 5);

        assert!(matches!(
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 0).await,
            Err(YorishiroError::ValidationFailed { .. })
        ));
        let (first, again) = tokio::join!(
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 2),
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 2),
        );
        let ids = first.unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids, again.unwrap());
        assert!(matches!(
            chunks::issue_reindex(db, &owner, job, VERSION, 6, 2).await,
            Err(YorishiroError::Conflict { .. })
        ));
        let mut covered = Vec::new();
        for &id in &ids {
            covered.extend(
                chunks::chunk_entity_ids(db, &saved(db, id).await)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(covered, expected);
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        request
            .put(&format!("/api/entities/{}", expected[0]))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&serde_json::json!({"data": {"title": "changed after issuance"}}))
            .await
            .assert_status(axum::http::StatusCode::OK);
        assert!(matches!(
            chunks::chunk_entity_ids(db, &saved(db, ids[0]).await).await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert!(matches!(
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 2).await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert!(matches!(
            chunks::claim_at(db, &owner, (&node).into(), ids[0], now()).await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert_eq!(saved(db, ids[0]).await.claim_attempt, 0);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "Assertions share one reindex snapshot and its staged rows"
)]
async fn reindex_completion_stages_vectors_atomically_without_publishing() {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use sea_orm::{PaginatorTrait, QuerySelect};

    use yorishiro::models::_entities::entity_entities as entities;
    use yorishiro::models::{compute_chunk_results, entity_embeddings};
    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&serde_json::json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
        let mut ids = Vec::new();
        for data in [
            serde_json::json!({"title": "first"}),
            serde_json::json!({"title": "second"}),
            serde_json::json!({}),
        ] {
            let response = request.post("/api/entities").add_header("Authorization", &auth)
                .json(&serde_json::json!({"schema_name":"note","entity_type":"note","data":data})).await;
            response.assert_status(StatusCode::CREATED);
            ids.push(response.json::<serde_json::Value>()["entity_id"].as_str().unwrap().parse::<Uuid>().unwrap());
        }
        ids[..2].sort_unstable();
        let mut tokens = Vec::new();
        for &id in &ids {
            tokens.push(entities::Entity::find_by_id(id).select_only().column(entities::Column::EmbeddingSyncToken)
                .into_tuple::<String>().one(db).await.unwrap().unwrap());
        }
        let provider: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: "http://127.0.0.1:1".into(), api_key: "test".into(), model: VERSION.into(), dimensions: 2,
            send_dimensions_param: false, query_instruction: String::new(), document_prefix: String::new(),
        }));
        ctx.shared_store.insert(provider);
        let job = parent(db, &owner).await;
        let id = chunks::issue_reindex(db, &owner, job, VERSION, 3, 3).await.unwrap()[0];
        let now = || chrono::Utc::now().fixed_offset();
        let node = nodes::register_at(db, &owner, VERSION, 1, now()).await.unwrap();
        let session = (&node).into();
        let claim = chunks::claim_at(db, &owner, session, id, now()).await.unwrap().unwrap();
        assert_eq!(claim.model_version, VERSION);
        let inputs = claim.reindex_inputs.unwrap();
        assert_eq!(inputs.iter().map(|input| input.entity_id).collect::<Vec<_>>(), ids[..2]);
        assert_eq!(inputs.iter().map(|input| &input.sync_token).collect::<Vec<_>>(), tokens[..2].iter().collect::<Vec<_>>());
        let mut texts = inputs.iter().map(|input| input.text.as_str()).collect::<Vec<_>>();
        texts.sort_unstable();
        assert_eq!(texts, ["title: first", "title: second"]);
        let first = chunks::ReindexVector { entity_id: ids[0], sync_token: &tokens[0], vector: &[1.0, 0.0] };
        let submit = |vectors| chunks::ReindexSubmission { chunk_id: id, attempt: claim.attempt, model: VERSION, vectors };
        assert!(chunks::complete_at(db, &owner, session, id, claim.attempt, now()).await.is_err());
        let second = chunks::ReindexVector { entity_id: ids[1], sync_token: &tokens[1], vector: &[0.0, 1.0] };
        let missing = [first];
        let repeated = [first, first];
        let wrong_width = [first, chunks::ReindexVector { vector: &[1.0], ..second }];
        let nonfinite = [first, chunks::ReindexVector { vector: &[f32::NAN, 0.0], ..second }];
        let no_text = [first, second, chunks::ReindexVector { entity_id: ids[2], sync_token: &tokens[2], ..second }];
        for (case, vectors) in [
            ("missing", &missing[..]), ("repeated", &repeated[..]),
            ("wrong width", &wrong_width[..]), ("nonfinite", &nonfinite[..]),
            ("no text", &no_text[..]),
        ] {
            let result = chunks::stage_reindex_at(&ctx, &owner, session, submit(vectors), now()).await;
            assert!(matches!(result, Err(YorishiroError::ValidationFailed { .. })), "{case}: {result:?}");
        }
        let vectors = [first, second];
        let wrong_model = chunks::ReindexSubmission { model: "other-model", ..submit(&vectors) };
        assert!(matches!(chunks::stage_reindex_at(&ctx, &owner, session, wrong_model, now()).await,
            Err(YorishiroError::ValidationFailed { .. })));
        let stale = [first, chunks::ReindexVector { sync_token: "stale", ..second }];
        assert!(matches!(chunks::stage_reindex_at(&ctx, &owner, session, submit(&stale), now()).await,
            Err(YorishiroError::Conflict { .. })));
        assert!(saved(db, id).await.completed_at.is_none());
        assert_eq!(compute_chunk_results::Entity::find().count(db).await.unwrap(), 0);
        let disagreement = chunks::stage_verified_reindex(&ctx, &owner, session, submit(&vectors), async |_, _| {
            Ok(vec![vec![1.0, 0.0], vec![0.0, 2.0]])
        }).await;
        assert!(matches!(disagreement, Err(YorishiroError::ValidationFailed { .. })));
        assert!(saved(db, id).await.completed_at.is_none());
        assert_eq!(compute_chunk_results::Entity::find().count(db).await.unwrap(), 0);
        let reversed = [second, first];
        assert!(chunks::stage_verified_reindex(&ctx, &owner, session, submit(&reversed), async |metadata, inputs| {
            assert_eq!(metadata.model, VERSION);
            assert_eq!(inputs[0].entity_id, ids[0]);
            Ok(vec![vec![1.0, 0.0], vec![0.0, 1.0]])
        }).await.unwrap());
        assert!(!chunks::stage_verified_reindex(&ctx, &owner, session, submit(&vectors), async |_, _| {
            panic!("completed attempts do not run the verifier")
        }).await.unwrap());
        assert!(!chunks::stage_reindex_at(&ctx, &owner, session, submit(&vectors), now()).await.unwrap());
        assert!(saved(db, id).await.completed_at.is_some());
        assert_eq!(compute_chunk_results::Entity::find().count(db).await.unwrap(), 2);
        assert_eq!(entity_embeddings::Entity::find().count(db).await.unwrap(), 0);
        assert_staged_vectors(db, id, &vectors).await;

        let stale_job = parent(db, &owner).await;
        let stale_chunk = chunks::issue_reindex(db, &owner, stale_job, VERSION, 3, 3).await.unwrap()[0];
        let stale_claim = chunks::claim_at(db, &owner, session, stale_chunk, now()).await.unwrap().unwrap();
        let stale_submission = chunks::ReindexSubmission {
            chunk_id: stale_chunk,
            attempt: stale_claim.attempt,
            ..submit(&vectors)
        };
        assert!(matches!(chunks::stage_verified_reindex(&ctx, &owner, session, stale_submission, async |_, _| {
            request.put(&format!("/api/entities/{}", ids[1])).add_header("Authorization", &auth)
                .json(&serde_json::json!({"data":{"title":"updated"}})).await.assert_status(StatusCode::OK);
            Ok(vec![vec![1.0, 0.0], vec![0.0, 1.0]])
        }).await,
            Err(YorishiroError::Conflict { .. })));
        assert!(saved(db, stale_chunk).await.completed_at.is_none());
        assert_eq!(compute_chunk_results::Entity::find().count(db).await.unwrap(), 2);
    }).await;
}

async fn assert_staged_vectors(
    db: &DatabaseConnection,
    id: Uuid,
    rows: &[chunks::ReindexVector<'_>],
) {
    use sea_orm::{DatabaseBackend, QuerySelect, entity::prelude::PgVector};
    use yorishiro::models::_entities::compute_chunk_results::{Column, Entity};

    for row in rows {
        let saved = Entity::find_by_id((id, row.entity_id))
            .select_only()
            .columns([Column::EmbeddingSyncToken, Column::Embedding]);
        if db.get_database_backend() == DatabaseBackend::Sqlite {
            let (token, vector) = saved
                .into_tuple::<(String, Vec<u8>)>()
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(token, row.sync_token);
            assert_eq!(vector, yorishiro::db::sqlite_vec_blob(row.vector));
        } else {
            let (token, vector) = saved
                .into_tuple::<(String, PgVector)>()
                .one(db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(token, row.sync_token);
            assert_eq!(vector.as_slice(), row.vector);
        }
    }
}

#[tokio::test]
async fn reindex_publication_waits_for_all_chunks_and_rolls_back_stale_vectors() {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    use serde_json::json;

    use yorishiro::models::_entities::{
        compute_chunk_results as staged, entity_embeddings as vectors,
        workspace_workspaces as workspaces,
    };
    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
        for title in ["first", "second"] {
            request.post("/api/entities").add_header("Authorization", &auth)
                .json(&json!({"schema_name":"note","entity_type":"note","data":{"title":title}}))
                .await.assert_status(StatusCode::CREATED);
        }
        ctx.shared_store.insert(Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: "http://127.0.0.1:1".into(), api_key: "test".into(), model: VERSION.into(),
            dimensions: 2, send_dimensions_param: false, query_instruction: String::new(),
            document_prefix: "doc: ".into(),
        })) as Arc<dyn EmbeddingProvider>);
        let job = parent(db, &owner).await;
        let chunk_ids = chunks::issue_reindex(db, &owner, job, VERSION, 2, 1).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 1, now()).await.unwrap();
        let session = (&node).into();
        for (id, vector) in chunk_ids.into_iter().zip([[1.0, 0.0], [0.0, 1.0]]) {
            assert!(!chunks::publish_reindex(&ctx, &owner, job).await.unwrap());
            assert_eq!(vectors::Entity::find().count(db).await.unwrap(), 0);
            let claim = chunks::claim_at(db, &owner, session, id, now()).await.unwrap().unwrap();
            let inputs = claim.reindex_inputs.unwrap();
            assert_eq!(inputs.len(), 1);
            let input = &inputs[0];
            let rows = [chunks::ReindexVector {
                entity_id: input.entity_id,
                sync_token: &input.sync_token,
                vector: &vector,
            }];
            let submission = chunks::ReindexSubmission {
                chunk_id: id, attempt: claim.attempt, model: VERSION, vectors: &rows,
            };
            assert!(chunks::stage_reindex_at(&ctx, &owner, session, submission, now()).await.unwrap());
        }
        assert!(chunks::publish_reindex(&ctx, &owner, job).await.unwrap());
        assert_eq!(vectors::Entity::find().count(db).await.unwrap(), 2);
        let workspace = workspaces::Entity::find_by_id(tenant.workspace_id).one(db).await.unwrap().unwrap();
        assert_eq!(workspace.embedding_model.as_deref(), Some(VERSION));
        assert_eq!(workspace.embedding_dimensions, Some(2));
        assert_eq!(workspace.embedding_document_prefix, "doc: ");
        assert!(!workspace.embedding_reindexing);

        // Change only the staged token to exercise the publication fence independently of workspace revisions.
        staged::Entity::update_many()
            .col_expr(staged::Column::EmbeddingSyncToken, sea_orm::sea_query::Expr::val("stale"))
            .filter(staged::Column::WorkspaceId.eq(tenant.workspace_id))
            .exec(db).await.unwrap();
        assert!(matches!(chunks::publish_reindex(&ctx, &owner, job).await,
            Err(YorishiroError::Conflict { .. })));
        assert_eq!(vectors::Entity::find().count(db).await.unwrap(), 2);
    }).await;
}

#[tokio::test]
async fn worker_reindex_preserves_live_chunks_and_replaces_stale_staging() {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use sea_orm::PaginatorTrait;
    use serde_json::json;

    use yorishiro::models::compute_chunk_results;
    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let owner = actor(&ctx.db, &tenant, tenant.owner_id).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
        request.post("/api/entities").add_header("Authorization", &auth)
            .json(&json!({"schema_name":"note","entity_type":"note","data":{"title":"first"}}))
            .await.assert_status(StatusCode::CREATED);
        let provider: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: "http://127.0.0.1:1".into(), api_key: "test".into(), model: VERSION.into(),
            dimensions: 2, send_dimensions_param: false, query_instruction: String::new(),
            document_prefix: String::new(),
        }));
        ctx.shared_store.insert(provider);
        let job = parent_named(&ctx.db, &owner, "reindex").await;
        let other = parent_named(&ctx.db, &owner, "reindex").await;
        let prepare = async |id| chunks::prepare_worker_reindex(&ctx, &owner, id).await.unwrap();
        let chunks::ReindexPreparation::Ready(original) = prepare(job).await else {
            panic!("reindex should issue work");
        };
        assert_eq!(prepare(job).await, chunks::ReindexPreparation::Ready(original.clone()));
        assert_eq!(prepare(other).await, chunks::ReindexPreparation::Waiting);

        let node = nodes::register_at(&ctx.db, &owner, VERSION, 1, now()).await.unwrap();
        let session = (&node).into();
        let claim = chunks::claim_at(&ctx.db, &owner, session, original[0], now()).await.unwrap().unwrap();
        let inputs = claim.reindex_inputs.unwrap();
        let input = &inputs[0];
        let rows = [chunks::ReindexVector {
            entity_id: input.entity_id, sync_token: &input.sync_token, vector: &[1.0, 0.0],
        }];
        let submission = chunks::ReindexSubmission {
            chunk_id: original[0], attempt: claim.attempt, model: VERSION, vectors: &rows,
        };
        assert!(chunks::stage_reindex_at(&ctx, &owner, session, submission, now()).await.unwrap());
        request.put(&format!("/api/entities/{}", input.entity_id)).add_header("Authorization", &auth)
            .json(&json!({"data":{"title":"edited"}})).await.assert_status(StatusCode::OK);
        let chunks::ReindexPreparation::Ready(replacement) = prepare(job).await else {
            panic!("stale work should be reissued");
        };
        assert_ne!(replacement, original);
        assert_eq!(compute_chunk_results::Entity::find().count(&ctx.db).await.unwrap(), 0);
        assert!(matches!(
            chunks::claim_at(&ctx.db, &owner, session, original[0], now()).await,
            Err(YorishiroError::NotFound { .. })
        ));
        let retry = chunks::claim_at(&ctx.db, &owner, session, replacement[0], now()).await.unwrap().unwrap();
        assert_eq!(retry.reindex_inputs.unwrap()[0].text, "title: edited");
    }).await;
}

#[tokio::test]
async fn reindex_fallback_embeds_only_on_the_tenant_worker_and_can_retry() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::http::StatusCode;
    use serde_json::json;

    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };

    boot_request::<App, _, _>(|request, mut ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let owner = actor(&ctx.db, &tenant, tenant.owner_id).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
        request.post("/api/entities").add_header("Authorization", &auth)
            .json(&json!({"schema_name":"note","entity_type":"note","data":{"title":"example"}}))
            .await.assert_status(StatusCode::CREATED);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let observed = observed.clone();
                async move {
                    assert_eq!(body["input"], json!(["doc: title: example"]));
                    let vector = if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                        json!([1.0])
                    } else {
                        json!([1.0, 0.0])
                    };
                    axum::Json(json!({"data":[{"index":0,"embedding":vector}]}))
                }
            }),
        )).await;
        let provider: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: server.url.clone(), api_key: "test".into(), model: VERSION.into(),
            dimensions: 2, send_dimensions_param: false, query_instruction: String::new(),
            document_prefix: "doc: ".into(),
        }));
        ctx.shared_store.insert(provider);
        let job = parent(&ctx.db, &owner).await;
        let id = chunks::issue_reindex(&ctx.db, &owner, job, VERSION, 1, 1).await.unwrap()[0];
        assert!(!chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        yorishiro::workers::start::configure(
            &mut ctx.config,
            &loco_rs::boot::StartMode::WorkerOnly {
                tags: vec![WorkerTarget::Tenant(tenant.tenant_id).tag()],
            },
        ).unwrap();
        let live = chrono::Utc::now().fixed_offset();
        let node = nodes::register_at(&ctx.db, &owner, VERSION, 1, live).await.unwrap();
        assert!(!chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        nodes::stop(&ctx.db, &owner, (&node).into()).await.unwrap();
        assert!(chunks::try_reindex_fallback(&ctx, &owner, id).await.is_err());
        assert!(saved(&ctx.db, id).await.completed_at.is_none());
        assert!(chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        assert!(!chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        assert!(chunks::publish_reindex(&ctx, &owner, job).await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }).await;
}

#[tokio::test]
async fn stopped_node_can_complete_its_current_attempt_only_once() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let first = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let second = chunks::issue(db, &owner, job, split(1)).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        let session = (&node).into();
        let claim = chunks::claim_at(db, &owner, session, first, now())
            .await
            .unwrap()
            .unwrap();
        nodes::stop(db, &owner, session).await.unwrap();
        let finished = now() + TimeDelta::seconds(1);
        assert!(
            !chunks::complete_at(db, &owner, session, first, claim.attempt + 1, finished)
                .await
                .unwrap()
        );
        let (left, right) = tokio::join!(
            chunks::complete_at(db, &owner, session, first, claim.attempt, finished),
            chunks::complete_at(db, &owner, session, first, claim.attempt, finished),
        );
        assert_ne!(left.unwrap(), right.unwrap());
        let completed = saved(db, first).await;
        assert_eq!(completed.completed_at, Some(finished));
        assert_eq!(completed.claim_attempt, claim.attempt);
        assert!(
            chunks::claim_at(db, &owner, session, second, finished)
                .await
                .unwrap()
                .is_none()
        );

        let rejoined = nodes::rejoin_at(db, &owner, session, finished)
            .await
            .unwrap();
        assert!(
            chunks::claim_at(db, &owner, (&rejoined).into(), first, finished)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            chunks::claim_at(db, &owner, (&rejoined).into(), second, finished)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(saved(db, first).await, completed);
    })
    .await;
}

#[tokio::test]
async fn expired_attempt_cannot_complete_after_node_rejoins() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let id = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        let session = (&node).into();
        let claim = chunks::claim_at(db, &owner, session, id, now())
            .await
            .unwrap()
            .unwrap();
        let before = saved(db, id).await;
        let expiry = node.lease_until.unwrap();
        let replacement =
            nodes::register_at(db, &owner, VERSION, 1, expiry - TimeDelta::seconds(1))
                .await
                .unwrap();
        let competitor = nodes::register_at(db, &owner, VERSION, 1, expiry)
            .await
            .unwrap();
        nodes::stop(db, &owner, session).await.unwrap();
        let replacement_session = (&replacement).into();
        assert!(
            chunks::claim_at(
                db,
                &owner,
                replacement_session,
                id,
                expiry - TimeDelta::microseconds(1),
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            !chunks::complete_at(db, &owner, session, id, claim.attempt, expiry)
                .await
                .unwrap()
        );
        assert_eq!(saved(db, id).await, before);
        let competitor_session = (&competitor).into();
        let (left, right) = tokio::join!(
            chunks::claim_at(db, &owner, replacement_session, id, expiry),
            chunks::claim_at(db, &owner, competitor_session, id, expiry),
        );
        let (winner, recovered) = match (left.unwrap(), right.unwrap()) {
            (Some(claim), None) => (replacement_session, claim),
            (None, Some(claim)) => (competitor_session, claim),
            results => panic!("expected exactly one replacement claim: {results:?}"),
        };
        assert_eq!(recovered.chunk_id, id);
        assert_eq!(recovered.split, claim.split);
        assert_eq!(recovered.attempt, claim.attempt + 1);
        assert_eq!(saved(db, id).await.claimed_node_id, Some(winner.id));
        let rejoined = nodes::rejoin_at(db, &owner, session, expiry).await.unwrap();
        for session in [session, (&rejoined).into()] {
            assert!(
                !chunks::complete_at(db, &owner, session, id, claim.attempt, expiry)
                    .await
                    .unwrap()
            );
        }
        assert!(
            chunks::complete_at(db, &owner, winner, id, recovered.attempt, expiry)
                .await
                .unwrap()
        );
    })
    .await;
}

#[tokio::test]
async fn issuance_is_stable_and_checked_against_parent_and_model() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let (left, right) = tokio::join!(
            chunks::issue(db, &owner, job, split(0)),
            chunks::issue(db, &owner, job, split(0))
        );
        let id = left.unwrap();
        assert_eq!(id, right.unwrap());
        let original = saved(db, id).await;
        assert!(matches!(
            chunks::issue(
                db,
                &owner,
                job,
                chunks::ChunkSpec {
                    range: 1..10,
                    ..split(0)
                }
            )
            .await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert!(matches!(
            chunks::issue(db, &owner, job, split(4)).await,
            Err(YorishiroError::ValidationFailed { .. })
        ));
        let wrong = nodes::register_at(db, &owner, "model-v2", 1, now())
            .await
            .unwrap();
        assert!(
            chunks::claim_at(db, &owner, (&wrong).into(), id, now())
                .await
                .unwrap()
                .is_none()
        );
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        jobs::Entity::finish(db, job, None, jobs::LifecycleStatus::Cancelled, None)
            .await
            .unwrap();
        assert!(
            chunks::claim_at(db, &owner, (&node).into(), id, now())
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            chunks::issue(db, &owner, job, split(1)).await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert_eq!(saved(db, id).await, original);
    })
    .await;
}

#[tokio::test]
async fn lease_boundary_and_rejoin_fence_old_sessions() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let first = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let second = chunks::issue(db, &owner, job, split(1)).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        assert_eq!(node.owner_user_id, Some(tenant.owner_id));
        let expires = node.lease_until.unwrap();
        let session = (&node).into();
        assert!(
            chunks::claim_at(
                db,
                &owner,
                session,
                first,
                expires - TimeDelta::microseconds(1)
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            chunks::claim_at(db, &owner, session, second, expires)
                .await
                .unwrap()
                .is_none()
        );
        let rejoined = nodes::rejoin_at(db, &owner, session, expires)
            .await
            .unwrap();
        assert_eq!(rejoined.id, node.id);
        assert_eq!(rejoined.generation, node.generation + 1);
        assert!(
            nodes::renew_at(db, &owner, session, expires + TimeDelta::seconds(1))
                .await
                .is_err()
        );
        assert!(
            chunks::claim_at(db, &owner, session, second, expires)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            chunks::claim_at(db, &owner, (&rejoined).into(), second, expires)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(saved(db, first).await.claim_generation, node.generation);
        assert_eq!(
            saved(db, second).await.claim_generation,
            rejoined.generation
        );
    })
    .await;
}

#[tokio::test]
async fn competing_claims_respect_chunk_uniqueness_and_node_capacity() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let first = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let second = chunks::issue(db, &owner, job, split(1)).await.unwrap();
        let third = chunks::issue(db, &owner, job, split(2)).await.unwrap();
        let a = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        let b = nodes::register_at(db, &owner, VERSION, 1, now())
            .await
            .unwrap();
        let (left, right) = tokio::join!(
            chunks::claim_at(db, &owner, (&a).into(), first, now()),
            chunks::claim_at(db, &owner, (&b).into(), first, now())
        );
        let (winner, loser, claim) = match (left.unwrap(), right.unwrap()) {
            (Some(claim), None) => (a, b, claim),
            (None, Some(claim)) => (b, a, claim),
            results => panic!("expected one claim: {results:?}"),
        };
        let row = saved(db, first).await;
        assert_eq!(
            (row.claimed_node_id, row.claim_attempt),
            (Some(winner.id), claim.attempt)
        );
        let session = (&loser).into();
        let (left, right) = tokio::join!(
            chunks::claim_at(db, &owner, session, second, now()),
            chunks::claim_at(db, &owner, session, third, now())
        );
        assert_ne!(left.unwrap().is_some(), right.unwrap().is_some());
        let rows = [saved(db, second).await, saved(db, third).await];
        assert_eq!(
            rows.iter()
                .filter(|row| row.claimed_node_id == Some(loser.id))
                .count(),
            1
        );
        assert_eq!(rows.iter().filter(|row| row.status == "pending").count(), 1);

        let next_job = parent(db, &owner).await;
        let next = chunks::issue(db, &owner, next_job, split(0)).await.unwrap();
        assert!(
            chunks::claim_at(db, &owner, session, next, now())
                .await
                .unwrap()
                .is_none()
        );
        jobs::Entity::finish(db, job, None, jobs::LifecycleStatus::Cancelled, None)
            .await
            .unwrap();
        assert!(
            chunks::claim_at(db, &owner, session, next, now())
                .await
                .unwrap()
                .is_some()
        );
    })
    .await;
}

#[tokio::test]
async fn stop_fences_new_work_even_with_a_live_lease() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        let first = chunks::issue(db, &owner, job, split(0)).await.unwrap();
        let second = chunks::issue(db, &owner, job, split(1)).await.unwrap();
        let node = nodes::register_at(db, &owner, VERSION, 2, now())
            .await
            .unwrap();
        let session = (&node).into();
        let (stop, claim) = tokio::join!(
            nodes::stop(db, &owner, session),
            chunks::claim_at(db, &owner, session, first, now())
        );
        assert_eq!(stop.unwrap().lease_until, node.lease_until);
        assert_eq!(
            saved(db, first).await.claimed_node_id,
            claim.unwrap().map(|_| node.id)
        );
        assert!(
            chunks::claim_at(db, &owner, session, second, now())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(saved(db, second).await.status, "pending");
    })
    .await;
}
