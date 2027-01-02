use yorishiro::App;
use yorishiro::edition::ee::models::tenant_billing;

use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn a_paying_tenant_keeps_its_stripe_customer() {
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let customer = async || {
            tenant_billing::get_billing(&ctx.db, tenant.tenant_id)
                .await
                .unwrap()
                .unwrap()
                .stripe_customer_id
        };
        let link = async |id| {
            tenant_billing::link_stripe_customer(&ctx.db, tenant.tenant_id, id)
                .await
                .unwrap();
        };
        link("cus_first").await;
        tenant_billing::set_plan(&ctx.db, tenant.tenant_id, "pro")
            .await
            .unwrap();
        assert!(
            tenant_billing::link_stripe_customer(&ctx.db, tenant.tenant_id, "cus_other")
                .await
                .is_err()
        );
        assert_eq!(customer().await.as_deref(), Some("cus_first"));

        tenant_billing::set_plan(&ctx.db, tenant.tenant_id, "free")
            .await
            .unwrap();
        link("cus_other").await;
        assert_eq!(customer().await.as_deref(), Some("cus_other"));
    })
    .await;
}
