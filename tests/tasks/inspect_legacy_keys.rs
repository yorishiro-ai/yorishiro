use sea_orm::{ActiveModelTrait, ActiveValue::Set};
use yorishiro::App;
use yorishiro::models::access_keys::{self, hash_key};

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn legacy_inventory_lists_only_keys_that_still_authenticate() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let insert = |prefix: &'static str, state: &'static str| {
            let db = ctx.db.clone();
            let tenant_id = tenant.tenant_id;
            async move {
                access_keys::ActiveModel {
                    tenant_id: Set(tenant_id),
                    key_hash: Set(hash_key(&format!("{prefix}_secret"))),
                    key_prefix: Set(prefix.into()),
                    revoked_at: Set((state == "revoked").then(|| chrono::Utc::now().fixed_offset())),
                    enabled: Set(state != "disabled"),
                    expires_at: Set((state == "expired")
                        .then(|| (chrono::Utc::now() - chrono::Duration::seconds(1)).fixed_offset())),
                    ..Default::default()
                }
                .insert(&db)
                .await
                .unwrap()
            }
        };
        let live = insert("ysr_live", "live").await;
        for state in ["revoked", "disabled", "expired"] {
            insert(state, state).await;
        }
        let inventory = access_keys::Entity::legacy_inventory(&ctx.db)
            .await
            .unwrap();
        let listed: Vec<_> = inventory
            .iter()
            .filter(|key| key.tenant_id == tenant.tenant_id)
            .collect();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].access_key_id, live.id);
        assert_eq!(listed[0].key_prefix, "ysr_live");
        assert!(listed[0].last_used_at.is_none());
        let json = serde_json::to_string(listed[0]).unwrap();
        assert!(
            !json.contains("key_hash") && !json.contains("secret"),
            "{json}"
        );
    })
    .await;
}
