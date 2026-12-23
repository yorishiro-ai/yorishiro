use loco_rs::task::{Task, Vars};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
use yorishiro::models::_entities::mcp_oauth_clients;

async fn insert(db: &sea_orm::DatabaseConnection, age_days: i64) -> uuid::Uuid {
    // Direct write (a): registration only stamps the current time, and a row of a chosen age cannot be made there.
    mcp_oauth_clients::ActiveModel {
        redirect_uris: Set(serde_json::json!(["http://127.0.0.1:8765/callback"])),
        created_at: Set((chrono::Utc::now() - chrono::Duration::days(age_days)).fixed_offset()),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn the_task_deletes_only_registrations_older_than_a_month() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let old = insert(&ctx.db, 31).await;
        let recent = insert(&ctx.db, 29).await;
        yorishiro::tasks::purge_oauth_clients::PurgeOauthClients
            .run(&ctx, &Vars::default())
            .await
            .unwrap();
        assert!(
            mcp_oauth_clients::Entity::find_by_id(old)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            mcp_oauth_clients::Entity::find_by_id(recent)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
    })
    .await;
}
