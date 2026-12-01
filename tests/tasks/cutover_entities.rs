use axum::http::StatusCode;
use loco_rs::task::Vars;
use sea_orm::sea_query::{Alias, Expr, ExprTrait};
use sea_orm::{ColumnTrait, DatabaseBackend, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::models::_entities::entity_entities::{Column, Entity};
use yorishiro::models::system_maintenance::{self, MaintenanceMode};

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, note_schema};

#[tokio::test]
async fn cutover_verification_requires_maintenance_and_rejects_changed_entities() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&note_schema("cutover", false))
            .await
            .assert_status(StatusCode::CREATED);
        let record = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"schema_name":"cutover","entity_type":"note","data":{"title":"before"}}))
            .await;
        record.assert_status(StatusCode::CREATED);
        let record = record.json::<Value>();
        let id = record["entity_id"].as_str().unwrap();
        let entity_id = uuid::Uuid::parse_str(id).unwrap();
        // A transfer tool may write JSON directly and preserve more digits than a JSON float can represent.
        let transfer_payload = async |data: &str| {
            let value = Expr::value(data.to_owned());
            let value = if ctx.db.get_database_backend() == DatabaseBackend::Postgres {
                value.cast_as(Alias::new("jsonb"))
            } else {
                value
            };
            Entity::update_many()
                .col_expr(Column::Data, value)
                .filter(Column::Id.eq(entity_id))
                .exec(&ctx.db)
                .await
                .unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source.json");
        let task = "cutover_entities".to_owned();
        let invoke = async |mode: &str| {
            let vars = Vars::from_cli_args(vec![
                ("mode".into(), mode.into()),
                ("manifest".into(), file.to_str().unwrap().into()),
            ]);
            loco_rs::boot::run_task::<App>(&ctx, Some(&task), &vars).await
        };
        let maintenance = async |mode| {
            system_maintenance::set(&ctx.db, mode, 30, None)
                .await
                .unwrap();
        };

        assert!(invoke("snapshot").await.is_err());
        assert!(!file.exists());
        transfer_payload(r#"{"title":"before","measure":0.123456789012345678901}"#).await;
        maintenance(MaintenanceMode::ReadOnly).await;
        assert!(invoke("snapshot").await.is_err());
        assert!(!file.exists());
        maintenance(MaintenanceMode::FullLock).await;
        invoke("snapshot").await.unwrap();
        assert!(
            invoke("snapshot").await.is_err(),
            "do not overwrite the source manifest"
        );
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"title":"after"}}))
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        request.get("/_ping").await.assert_status_ok();

        transfer_payload(r#"{"measure":1.23456789012345678901e-1,"title":"before"}"#).await;
        invoke("verify").await.unwrap();
        transfer_payload(r#"{"measure":0.123456789012345678902,"title":"before"}"#).await;
        let loco_rs::Error::CustomError(StatusCode::CONFLICT, detail) =
            invoke("verify").await.unwrap_err()
        else {
            panic!("expected an entity verification conflict");
        };
        assert!(
            detail.errors.unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("entity verification failed")
        );
        assert_eq!(
            system_maintenance::get(&ctx.db).await.unwrap().mode,
            MaintenanceMode::FullLock
        );

        transfer_payload(r#"{"title":"before","measure":0.123456789012345678901}"#).await;
        invoke("verify").await.unwrap();
        maintenance(MaintenanceMode::Off).await;
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"title":"after"}}))
            .await
            .assert_status_ok();
    })
    .await;
}
