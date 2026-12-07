use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use loco_rs::app::AppContext;
use sea_orm::TransactionTrait;
use serde_json::json;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::models::{inference_jobs, inference_proposals};
use yorishiro::models::{entity_entities, schema_schemas};

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn prepare(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
) -> (Uuid, entity_entities::EntityRecord) {
    let fixture = TestTenant::create(request, ctx, TenantArgs::default()).await;
    let db = &ctx.db;
    let v1 = serde_json::from_value(json!({
        "name": "notes",
        "entity_types": {"note": {"fields": {"title": {"type": "string", "required": true}}}}
    }))
    .expect("parse v1");
    schema_schemas::create_schema(
        db,
        fixture.tenant_id,
        fixture.workspace_id,
        v1,
        schema_schemas::SchemaOrigin::Inherit,
    )
    .await
    .expect("create v1");
    let entity = entity_entities::create(
        db,
        fixture.workspace_id,
        entity_entities::CreateEntityInput {
            schema_name: "notes".into(),
            entity_type: "note".into(),
            data: json!({"title": "original"}),
        },
        None,
    )
    .await
    .expect("create entity");

    let v2 = serde_json::from_value(json!({
        "name": "notes",
        "entity_types": {"note": {"fields": {
            "title": {"type": "string", "required": true},
            "body": {"type": "string", "required": true}
        }}}
    }))
    .expect("parse v2");
    schema_schemas::create_schema(
        db,
        fixture.tenant_id,
        fixture.workspace_id,
        v2,
        schema_schemas::SchemaOrigin::Inherit,
    )
    .await
    .expect("create v2");

    (fixture.workspace_id, entity)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the transaction replay and confirmation check use the same persisted proposal"
)]
async fn proposals_are_idempotent_and_confirmation_is_validated_and_undoable() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let (workspace_id, entity) = prepare(&request, &ctx).await;
        let db = ctx.db.clone();
        let active = schema_schemas::get_active_schema(&db, workspace_id, "notes")
            .await
            .expect("active schema");
        let job_id = Uuid::now_v7();
        inference_jobs::create(&db, job_id, workspace_id, "notes")
            .await
            .expect("create job");
        inference_jobs::claim(&db, job_id).await.expect("claim job");
        let first = crate::ee::inference_fixtures::record_batch(
            &db,
            workspace_id,
            job_id,
            active.id,
            active.version,
            [(entity.id, "body".into(), json!("inferred"))],
        )
        .await
        .expect("record proposal");
        let replay = db.begin().await.unwrap();
        let retry = crate::ee::inference_fixtures::record_batch(
            &replay,
            workspace_id,
            job_id,
            active.id,
            active.version,
            [(entity.id, "body".into(), json!("inferred"))],
        )
        .await
        .expect("retry proposal");
        assert_eq!(
            inference_proposals::for_job(&replay, workspace_id, job_id)
                .await
                .expect("replay leaves the transaction usable")
                .len(),
            1
        );
        replay.commit().await.unwrap();
        assert_eq!(first, 1);
        assert_eq!(retry, 0);
        let attempt = inference_jobs::get(&db, job_id)
            .await
            .unwrap()
            .unwrap()
            .attempt;
        assert!(
            inference_proposals::record_batch_attempt(
                &db,
                workspace_id,
                job_id,
                attempt - 1,
                active.id,
                active.version,
                [(entity.id, "body".into(), json!("stale attempt"))],
            )
            .await
            .is_err()
        );
        assert_eq!(
            inference_proposals::for_job(&db, workspace_id, job_id)
                .await
                .unwrap()[0]
                .proposed,
            json!("inferred")
        );
        crate::ee::inference_fixtures::complete(&db, job_id, 0, 0)
            .await
            .expect("complete job");
        assert_eq!(
            entity_entities::get(&db, workspace_id, entity.id)
                .await
                .unwrap()
                .data,
            json!({"title": "original"})
        );

        let txn = db.begin().await.unwrap();
        let report = inference_proposals::confirm(&txn, workspace_id, job_id, None)
            .await
            .expect("confirm proposals");
        txn.commit().await.unwrap();
        assert_eq!(report.confirmed, 1);
        let confirmed = entity_entities::get(&db, workspace_id, entity.id)
            .await
            .unwrap();
        assert_eq!(confirmed.data["body"], "inferred");
        assert_eq!(confirmed.schema_id, active.id);

        assert!(
            inference_proposals::confirm(&db, workspace_id, job_id, None)
                .await
                .is_err()
        );
        let undo = entity_entities::undo_job(&db, workspace_id, job_id)
            .await
            .expect("undo confirmation");
        assert_eq!(undo.restored, 1);
        assert_eq!(
            entity_entities::get(&db, workspace_id, entity.id)
                .await
                .unwrap()
                .data,
            json!({"title": "original"})
        );
    })
    .await;
}

#[tokio::test]
async fn invalid_and_discarded_proposals_never_write_entities() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let (workspace_id, entity) = prepare(&request, &ctx).await;
        let db = ctx.db.clone();
        let active = schema_schemas::get_active_schema(&db, workspace_id, "notes")
            .await
            .expect("active schema");

        let invalid_job = Uuid::now_v7();
        inference_jobs::create(&db, invalid_job, workspace_id, "notes")
            .await
            .unwrap();
        inference_jobs::claim(&db, invalid_job).await.unwrap();
        crate::ee::inference_fixtures::record_batch(
            &db,
            workspace_id,
            invalid_job,
            active.id,
            active.version,
            [(entity.id, "body".into(), json!(42))],
        )
        .await
        .unwrap();
        crate::ee::inference_fixtures::complete(&db, invalid_job, 0, 0)
            .await
            .unwrap();
        let invalid = inference_proposals::confirm(&db, workspace_id, invalid_job, None)
            .await
            .unwrap();
        assert_eq!(invalid.invalid, 1);

        for job_id in [Uuid::now_v7(), Uuid::now_v7()] {
            inference_jobs::create(&db, job_id, workspace_id, "notes")
                .await
                .unwrap();
            inference_jobs::claim(&db, job_id).await.unwrap();
            crate::ee::inference_fixtures::record_batch(
                &db,
                workspace_id,
                job_id,
                active.id,
                active.version,
                [(entity.id, "body".into(), json!("never applied"))],
            )
            .await
            .unwrap();
            crate::ee::inference_fixtures::complete(&db, job_id, 0, 0)
                .await
                .unwrap();
            let changed = inference_proposals::discard(&db, workspace_id, job_id)
                .await
                .unwrap()
                .changed;
            assert_eq!(changed, 1);
        }
        assert_eq!(
            entity_entities::get(&db, workspace_id, entity.id)
                .await
                .unwrap()
                .data,
            json!({"title": "original"})
        );
    })
    .await;
}

#[tokio::test]
async fn incomplete_and_failed_jobs_cannot_change_proposals() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let (workspace_id, entity) = prepare(&request, &ctx).await;
        let db = ctx.db.clone();
        let active = schema_schemas::get_active_schema(&db, workspace_id, "notes")
            .await
            .unwrap();

        for failed in [false, true] {
            let job_id = Uuid::now_v7();
            inference_jobs::create(&db, job_id, workspace_id, "notes")
                .await
                .unwrap();
            inference_jobs::claim(&db, job_id).await.unwrap();
            crate::ee::inference_fixtures::record_batch(
                &db,
                workspace_id,
                job_id,
                active.id,
                active.version,
                [(entity.id, "body".into(), json!("not actionable"))],
            )
            .await
            .unwrap();
            if failed {
                crate::ee::inference_fixtures::fail(&db, job_id, "provider failed")
                    .await
                    .unwrap();
            }
            assert!(
                inference_proposals::confirm(&db, workspace_id, job_id, None)
                    .await
                    .is_err()
            );
            assert!(
                inference_proposals::discard(&db, workspace_id, job_id)
                    .await
                    .is_err()
            );
            if !failed {
                crate::ee::inference_fixtures::fail(&db, job_id, "stopped")
                    .await
                    .unwrap();
            }
        }
    })
    .await;
}

#[tokio::test]
async fn edited_entities_make_pending_proposals_stale() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let (workspace_id, entity) = prepare(&request, &ctx).await;
        let db = ctx.db.clone();
        let active = schema_schemas::get_active_schema(&db, workspace_id, "notes")
            .await
            .unwrap();
        let job_id = Uuid::now_v7();
        inference_jobs::create(&db, job_id, workspace_id, "notes")
            .await
            .unwrap();
        inference_jobs::claim(&db, job_id).await.unwrap();
        crate::ee::inference_fixtures::record_batch(
            &db,
            workspace_id,
            job_id,
            active.id,
            active.version,
            [(entity.id, "body".into(), json!("inferred"))],
        )
        .await
        .unwrap();
        crate::ee::inference_fixtures::complete(&db, job_id, 0, 0)
            .await
            .unwrap();

        entity_entities::update(
            &db,
            workspace_id,
            entity_entities::UpdateEntityInput {
                id: entity.id,
                data: json!({"title": "edited", "body": "already filled"}),
                updated_by: None,
                expected_updated_at: None,
            },
        )
        .await
        .unwrap();
        let report = inference_proposals::confirm(&db, workspace_id, job_id, None)
            .await
            .unwrap();
        assert_eq!(report.stale, 1);
        assert_eq!(
            entity_entities::get(&db, workspace_id, entity.id)
                .await
                .unwrap()
                .data,
            json!({"title": "edited", "body": "already filled"})
        );
    })
    .await;
}

#[tokio::test]
async fn proposals_for_an_archived_schema_are_stale_not_an_error() {
    use sea_orm::EntityTrait;
    boot_request::<App, _, _>(|request, ctx| async move {
        let (workspace_id, entity) = prepare(&request, &ctx).await;
        let db = ctx.db.clone();
        let active = schema_schemas::get_active_schema(&db, workspace_id, "notes")
            .await
            .unwrap();
        let job_id = Uuid::now_v7();
        inference_jobs::create(&db, job_id, workspace_id, "notes")
            .await
            .unwrap();
        inference_jobs::claim(&db, job_id).await.unwrap();
        crate::ee::inference_fixtures::record_batch(
            &db,
            workspace_id,
            job_id,
            active.id,
            active.version,
            [(entity.id, "body".into(), json!("inferred"))],
        )
        .await
        .unwrap();
        crate::ee::inference_fixtures::complete(&db, job_id, 0, 0)
            .await
            .unwrap();

        let tenant_id =
            yorishiro::models::_entities::workspace_workspaces::Entity::find_by_id(workspace_id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .tenant_id;
        let root = crate::requests::fixtures::issue_login(&db, tenant_id, None)
            .await
            .plaintext;
        request
            .post(&format!("/api/schemas/{}:archive", active.id))
            .add_header("Authorization", format!("Bearer {root}"))
            .add_header("x-workspace-id", workspace_id.to_string())
            .await
            .assert_status_ok();

        let report = inference_proposals::confirm(&db, workspace_id, job_id, None)
            .await
            .expect("an archived schema leaves the proposals stale");
        assert_eq!(report.stale, 1);
        assert_eq!(report.confirmed, 0);
    })
    .await;
}
