use axum::http::StatusCode;
use yorishiro::App;

use crate::requests::fixtures::TestTenant;

#[tokio::test]
async fn a_filter_that_is_not_a_json_object_is_refused() {
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        for filter in ["null", "5", "%5B1%5D"] {
            request
                .get(&format!("/api/entities?filter={filter}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
    })
    .await;
}
