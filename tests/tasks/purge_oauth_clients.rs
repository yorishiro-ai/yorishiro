use loco_rs::task::{Task, Vars};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
use yorishiro::models::_entities::mcp_oauth_clients;

async fn insert(
    db: &sea_orm::DatabaseConnection,
    created_days: i64,
    used_days: Option<i64>,
) -> uuid::Uuid {
    let age = |days: i64| (chrono::Utc::now() - chrono::Duration::days(days)).fixed_offset();
    // Direct write (a): registration only stamps the current time, and a row of a chosen age cannot be made there.
    mcp_oauth_clients::ActiveModel {
        redirect_uris: Set(serde_json::json!(["http://127.0.0.1:8765/callback"])),
        created_at: Set(age(created_days)),
        last_used_at: Set(used_days.map(age)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn the_task_deletes_only_registrations_not_used_for_a_month() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let stale = insert(&ctx.db, 40, Some(32)).await;
        let active = insert(&ctx.db, 40, Some(1)).await;
        let unused = insert(&ctx.db, 40, None).await;
        let recent = insert(&ctx.db, 29, None).await;
        yorishiro::tasks::purge_oauth_clients::PurgeOauthClients
            .run(&ctx, &Vars::default())
            .await
            .unwrap();
        let gone = |id| {
            let db = ctx.db.clone();
            async move {
                mcp_oauth_clients::Entity::find_by_id(id)
                    .one(&db)
                    .await
                    .unwrap()
                    .is_none()
            }
        };
        assert!(gone(stale).await, "unused for a month");
        assert!(!gone(active).await, "an old registration still in use");
        assert!(gone(unused).await, "never used and a month old");
        assert!(!gone(recent).await, "a recent registration");
    })
    .await;
}
