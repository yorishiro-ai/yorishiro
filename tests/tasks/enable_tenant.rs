use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, disable_tenant};
use axum::http::StatusCode;
use loco_rs::task::Vars;
use yorishiro::App;
use yorishiro::models::tenant_tenants;

#[tokio::test]
async fn operator_enablement_requires_confirmation_and_lets_the_root_sign_in_again() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let args = TenantArgs::default();
        let credentials = serde_json::json!({
            "email": args.owner_email,
            "password": args.owner_password,
        });
        let tenant = TestTenant::create(&request, &ctx, args).await;
        disable_tenant(&ctx, tenant.tenant_id).await;
        let run = async |confirmation: uuid::Uuid| {
            loco_rs::boot::run_task::<App>(
                &ctx,
                Some(&"enable_tenant".to_owned()),
                &Vars::from_cli_args(vec![
                    ("tenant_id".into(), tenant.tenant_id.to_string()),
                    ("confirmed_tenant_id".into(), confirmation.to_string()),
                ]),
            )
            .await
        };
        assert!(run(uuid::Uuid::new_v4()).await.is_err());
        run(tenant.tenant_id).await.unwrap();
        assert_eq!(
            tenant_tenants::Model::find_by_id(&ctx.db, tenant.tenant_id)
                .await
                .unwrap()
                .disabled_at,
            None
        );
        request
            .post("/auth/root/login")
            .json(&credentials)
            .await
            .assert_status_ok();
        // Keys revoked by the disablement stay revoked.
        request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}
