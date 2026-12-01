#[cfg(feature = "enterprise")]
mod requests;

use axum::http::StatusCode;
use serde_json::Value;
use yorishiro::App;
use yorishiro::models::access_keys::WORKSPACE_HEADER;

use crate::requests::boot_request;

#[tokio::test]
async fn caller_identity_advertises_its_optional_workspace_selector() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        let response = request.get("/docs/openapi.json").await;
        response.assert_status(StatusCode::OK);
        let document: Value = response.json();
        let operation = &document["paths"]["/api/caller-identity"]["get"];
        let header = operation["parameters"]
            .as_array()
            .expect("caller identity parameters")
            .iter()
            .find(|parameter| parameter["in"] == "header" && parameter["name"] == WORKSPACE_HEADER)
            .expect("workspace selector");
        assert_eq!(header["schema"]["format"], "uuid");
        assert_ne!(header["required"], true);
    })
    .await;
}
