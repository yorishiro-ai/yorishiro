use crate::requests::boot_request;
use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;
use yorishiro::App;

use crate::requests::fixtures::{TenantArgs, TestTenant};

fn note_definition() -> serde_json::Value {
    crate::requests::fixtures::note_schema("crm-starter", false)
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn listings(request: &loco_rs::TestServer, key: &str) -> Vec<serde_json::Value> {
    let mut templates = Vec::new();
    for page in 0.. {
        let response = request
            .get(&format!("/api/marketplace?limit=200&offset={}", page * 200))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let batch: Vec<serde_json::Value> = response.json();
        let last = batch.len() < 200;
        templates.extend(batch);
        if last {
            return templates;
        }
    }
    unreachable!()
}

/// SQLite holds one tenant, so the cross-tenant marketplace answers `501` with a stable code rather than failing inside a query.
#[tokio::test]
async fn the_marketplace_answers_501_on_sqlite() {
    if !crate::require_sqlite_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let mut owner = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        owner.api_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, owner.tenant_id, owner.owner_id)
                .await;

        let listing = request
            .get("/api/marketplace")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .await;
        assert_eq!(listing.status_code(), StatusCode::NOT_IMPLEMENTED);
        let body: serde_json::Value = listing.json();
        assert_eq!(body["error"]["code"], "backend_unsupported");
        let session = crate::controllers::mcp::initialize(&request).await;
        let response = crate::controllers::mcp::mcp_call(
            &request,
            &session,
            &owner.api_key,
            2,
            "tools/call",
            serde_json::json!({"name": "list_marketplace_templates", "arguments": {}}),
        )
        .await;
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(response["result"]["structuredContent"], body);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("requires PostgreSQL")
        );
    })
    .await;
}

/// The full publish -> list -> fork -> review round trip, and the decisions along the way: a draft never appears in the public listing, version numbers are assigned server-side, and a fork is a private ('tenant') copy of a forker's own, distinct from the original.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one publication history follows the same listing across draft, public, forked, reviewed, and withdrawn states with two tenants"
)]
async fn publish_list_fork_and_review_round_trip() {
    // The marketplace spans tenants, so its listing and publishing queries are PostgreSQL-only.
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let mut owner = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        owner.api_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, owner.tenant_id, owner.owner_id)
                .await;

        let session = crate::controllers::mcp::initialize(&request).await;
        let draft = request
            .post("/api/marketplace/00000000-0000-0000-0000-000000000000/versions")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition()}))
            .await;
        assert_eq!(
            draft.status_code(),
            StatusCode::NOT_FOUND,
            "response: {:?}",
            draft.text()
        );

        let create_template = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({
                "title": "crm-starter",
                "definition": note_definition(),
                "locale": "ja",
                "categories": ["crm"],
                "resource_tags": {"team": "internal"},
            }))
            .await;
        assert_eq!(
            create_template.status_code(),
            201,
            "response: {:?}",
            create_template.text()
        );
        let template_id: Uuid = create_template.json::<serde_json::Value>()["template_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        let member = request
            .post("/api/users")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"user_name":"marketplace-delegate","password":"marketplace-password"}))
            .await;
        member.assert_status(StatusCode::CREATED);
        let member_id = member.json::<serde_json::Value>()["user_id"].clone();
        let login = request
            .post("/auth/tenant/login")
            .json(&json!({"tenant_id":owner.tenant_id,"user_name":"marketplace-delegate","password":"marketplace-password"}))
            .await;
        login.assert_status_ok();
        let delegated_key = login.json::<serde_json::Value>()["access_key"]
            .as_str()
            .unwrap()
            .to_owned();
        let actions = [
            "marketplace:ListMarketplaceTemplates",
            "marketplace:ListMarketplaceVersions",
            "marketplace:ListMarketplaceReviews",
            "marketplace:PublishMarketplaceVersion",
            "marketplace:CreateMarketplaceReview",
            "marketplace:ForkMarketplaceTemplate",
            "marketplace:UpdateMarketplaceVisibility",
        ];
        let document = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":actions,
            "Resource":[format!("yrn:tenant:{}", owner.tenant_id)]}]});
        let policy = request
            .post("/api/policies")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"name":"marketplace-delegate","document":document}))
            .await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let attachment = format!(
            "/api/users/{}/policies/{policy_id}",
            member_id.as_str().unwrap()
        );
        for effect in ["implicit", "deny"] {
            if effect == "deny" {
                let mut denied = document.clone();
                denied["Statement"][0]["Effect"] = json!("Deny");
                crate::requests::fixtures::replace_policy_document(
                    &request,
                    &format!("Bearer {}", owner.api_key),
                    &policy_id,
                    &denied,
                )
                .await;
                request
                    .put(&attachment)
                    .add_header("Authorization", format!("Bearer {}", owner.api_key))
                    .await
                    .assert_status(StatusCode::NO_CONTENT);
            }
            for path in [
                "/api/marketplace".to_owned(),
                format!("/api/marketplace/{template_id}/versions"),
                format!("/api/marketplace/{template_id}/reviews"),
            ] {
                request
                    .get(&path)
                    .add_header("Authorization", format!("Bearer {delegated_key}"))
                    .await
                    .assert_status(StatusCode::FORBIDDEN);
            }
            request
                .post(&format!("/api/marketplace/{template_id}/versions"))
                .add_header("Authorization", format!("Bearer {delegated_key}"))
                .json(&json!({"definition":note_definition()}))
                .await
                .assert_status(StatusCode::FORBIDDEN);
            request
                .post(&format!("/api/marketplace/{template_id}/reviews"))
                .add_header("Authorization", format!("Bearer {delegated_key}"))
                .json(&json!({"rating":5}))
                .await
                .assert_status(StatusCode::FORBIDDEN);
            request
                .post(&format!("/api/marketplace/{template_id}/fork"))
                .add_header("Authorization", format!("Bearer {delegated_key}"))
                .await
                .assert_status(StatusCode::FORBIDDEN);
            request
                .put(&format!("/api/marketplace/{template_id}/visibility"))
                .add_header("Authorization", format!("Bearer {delegated_key}"))
                .json(&json!({"visibility":"community"}))
                .await
                .assert_status(StatusCode::FORBIDDEN);
            for (index, (name, arguments)) in [
                ("list_marketplace_templates", json!({})),
                (
                    "list_marketplace_versions",
                    json!({"template_id":template_id}),
                ),
                (
                    "list_marketplace_reviews",
                    json!({"template_id":template_id}),
                ),
                (
                    "publish_marketplace_version",
                    json!({"template_id":template_id,"definition":note_definition()}),
                ),
                (
                    "create_marketplace_review",
                    json!({"template_id":template_id,"rating":5}),
                ),
                (
                    "fork_marketplace_template",
                    json!({"template_id":template_id}),
                ),
                (
                    "update_marketplace_visibility",
                    json!({"template_id":template_id,"visibility":"community"}),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let response = crate::controllers::mcp::mcp_call(
                    &request,
                    &session,
                    &delegated_key,
                    i64::try_from(index).unwrap() + 10,
                    "tools/call",
                    json!({"name":name,"arguments":arguments}),
                )
                .await;
                assert_eq!(
                    response["result"]["structuredContent"]["error"]["code"], "access_denied",
                    "{name}: {response}"
                );
            }
        }
        crate::requests::fixtures::replace_policy_document(
            &request,
            &format!("Bearer {}", owner.api_key),
            &policy_id,
            &document,
        )
        .await;
        request
            .get("/api/marketplace")
            .add_header("Authorization", format!("Bearer {delegated_key}"))
            .await
            .assert_status_ok();
        request
            .delete(&attachment)
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get("/api/marketplace")
            .add_header("Authorization", format!("Bearer {delegated_key}"))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        let invalid_visibility = request
            .put(&format!("/api/marketplace/{template_id}/visibility"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"visibility": "paused"}))
            .await;
        assert_eq!(
            invalid_visibility.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let invalid_body: serde_json::Value = invalid_visibility.json();
        assert_eq!(
            invalid_body["error"]["message"],
            "unknown visibility 'paused'"
        );
        assert_eq!(
            invalid_body["error"]["hint"],
            "use 'tenant' to keep it private, 'unlisted' to share it by link, or 'community' to list it"
        );

        let unchanged = request
            .get(&format!("/api/template-library/{template_id}"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .await;
        assert_eq!(unchanged.status_code(), StatusCode::OK);
        assert_eq!(
            unchanged.json::<serde_json::Value>()["visibility"],
            "tenant"
        );

        let make_community = request
            .put(&format!("/api/marketplace/{template_id}/visibility"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"visibility": "community"}))
            .await;
        assert_eq!(
            make_community.status_code(),
            204,
            "response: {:?}",
            make_community.text()
        );

        let empty_body = listings(&request, &owner.api_key).await;
        assert!(
            empty_body
                .iter()
                .all(|template| template["template_id"] != template_id.to_string()),
            "a community template with no published version must not be listed: {empty_body:?}"
        );

        let invalid_publish = request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition(), "status": "paused"}))
            .await;
        assert_eq!(
            invalid_publish.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY
        );

        request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": 42, "status": "stable"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        let versions_after_invalid: Vec<serde_json::Value> = request
            .get(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .await
            .json();
        assert_eq!(versions_after_invalid, [] as [serde_json::Value; 0]);

        let publish_draft = request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition()}))
            .await;
        assert_eq!(
            publish_draft.status_code(),
            201,
            "response: {:?}",
            publish_draft.text()
        );
        assert_eq!(publish_draft.json::<serde_json::Value>()["status"], "draft");

        let publish_v1 = request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition(), "status": "stable"}))
            .await;
        assert_eq!(
            publish_v1.json::<serde_json::Value>()["version"].as_i64(),
            Some(2),
            "the second version must be numbered 2"
        );

        let publish_pre = request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition(), "status": "pre"}))
            .await;
        assert_eq!(publish_pre.status_code(), StatusCode::CREATED);
        assert_eq!(publish_pre.json::<serde_json::Value>()["status"], "pre");

        let publish_v2 = request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition(), "status": "stable"}))
            .await;
        assert_eq!(
            publish_v2.json::<serde_json::Value>()["version"].as_i64(),
            Some(4),
            "the next publish must be numbered one past the last, not caller-supplied"
        );

        let listing_body = listings(&request, &owner.api_key).await;
        let listed = listing_body
            .iter()
            .find(|template| template["template_id"] == template_id.to_string())
            .expect("published template must be listed");
        assert_eq!(listed["latest_stable_version"].as_i64(), Some(4));

        let versions: Vec<serde_json::Value> = request
            .get(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .await
            .json();
        assert_eq!(
            versions
                .iter()
                .map(|version| version["status"].as_str())
                .collect::<Vec<_>>(),
            vec![Some("stable"), Some("pre"), Some("stable"), Some("draft")]
        );
        assert!(versions.iter().all(|version| version.get("version_id").is_none()));
        for (index, (name, path, arguments)) in [
            ("list_marketplace_templates", "/api/marketplace".to_owned(), json!({})),
            (
                "list_marketplace_versions",
                format!("/api/marketplace/{template_id}/versions"),
                json!({"template_id":template_id}),
            ),
            (
                "get_marketplace_version",
                format!("/api/marketplace/{template_id}/versions/2"),
                json!({"template_id":template_id,"version":2}),
            ),
            (
                "list_marketplace_reviews",
                format!("/api/marketplace/{template_id}/reviews"),
                json!({"template_id":template_id}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let rest: serde_json::Value = request
                .get(&path)
                .add_header("Authorization", format!("Bearer {}", owner.api_key))
                .await
                .json();
            let mcp = crate::controllers::mcp::mcp_call(
                &request,
                &session,
                &owner.api_key,
                i64::try_from(index).unwrap() + 30,
                "tools/call",
                json!({"name":name,"arguments":arguments}),
            )
            .await;
            assert_eq!(crate::controllers::mcp::tool_result_json(&mcp), rest, "{name}");
        }

        let mut forker = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        forker.api_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, forker.tenant_id, forker.owner_id)
                .await;
        assert_ne!(forker.tenant_id, owner.tenant_id);
        let listing_path = format!("/api/marketplace/{template_id}");
        let foreign_auth = format!("Bearer {}", forker.api_key);
        let detail = request.get(&listing_path).add_header("Authorization", &foreign_auth).await;
        detail.assert_status_ok();
        assert_eq!(&detail.json::<serde_json::Value>(), listed);
        assert!(listed.get("resource_tags").is_none());
        let shared = request.get(&format!("/api/template-library/{template_id}"))
            .add_header("Authorization", &foreign_auth).await;
        shared.assert_status_ok();
        assert_eq!(shared.json::<serde_json::Value>()["resource_tags"], json!({}));
        let published = request.get(&format!("{listing_path}/versions/4"))
            .add_header("Authorization", &foreign_auth).await;
        published.assert_status_ok();
        assert_eq!(published.json::<serde_json::Value>(), versions[0]);
        request.get(&format!("{listing_path}/versions/1"))
            .add_header("Authorization", &foreign_auth).await.assert_status(StatusCode::NOT_FOUND);

        let fork = request
            .post(&format!("/api/marketplace/{template_id}/fork"))
            .add_header("Authorization", format!("Bearer {}", forker.api_key))
            .await;
        assert_eq!(
            fork.status_code(),
            StatusCode::CREATED,
            "response: {:?}",
            fork.text()
        );
        let forked_id: Uuid = fork.json::<serde_json::Value>()["template_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(
            forked_id, template_id,
            "a fork is a new template, not the original"
        );
        let library_item = request
            .get(&format!("/api/template-library/{forked_id}"))
            .add_header("Authorization", &foreign_auth)
            .await;
        library_item.assert_status_ok();
        let library_item = library_item.json::<serde_json::Value>();
        assert_eq!(library_item["locale"], "ja");
        assert_eq!(library_item["categories"], json!(["crm"]));
        assert_eq!(library_item["resource_tags"], json!({}));

        let listing_after_fork_body = listings(&request, &owner.api_key).await;
        assert!(
            listing_after_fork_body
                .iter()
                .all(|template| template["template_id"] != forked_id.to_string()),
            "a freshly forked template must not itself be community-visible: \
             {listing_after_fork_body:?}"
        );

        let review = request
            .post(&format!("/api/marketplace/{template_id}/reviews"))
            .add_header("Authorization", format!("Bearer {}", forker.api_key))
            .json(&json!({"rating": 5, "comment": "does the job"}))
            .await;
        assert_eq!(
            review.status_code(),
            StatusCode::OK,
            "response: {:?}",
            review.text()
        );

        let replaced = crate::controllers::mcp::call_tool(
            &request,
            &session,
            &forker.api_key,
            "create_marketplace_review",
            json!({"template_id": template_id, "rating": 5, "comment": "updated through MCP"}),
        )
        .await;
        let replaced = crate::controllers::mcp::tool_result_json(&replaced);
        assert_eq!(replaced["review_id"], review.json::<serde_json::Value>()["review_id"]);
        let listed = request
            .get(&format!("/api/marketplace/{template_id}/reviews"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .await;
        listed.assert_status_ok();
        assert_eq!(listed.json::<Vec<serde_json::Value>>(), vec![replaced.clone()]);
        assert_eq!(replaced["comment"], "updated through MCP");

        let listing_with_review_body = listings(&request, &owner.api_key).await;
        let reviewed = listing_with_review_body
            .iter()
            .find(|template| template["template_id"] == template_id.to_string())
            .expect("reviewed template must be listed");
        assert_eq!(reviewed["review_count"].as_i64(), Some(1));
        assert_eq!(reviewed["average_rating"].as_f64(), Some(5.0));
        assert!(reviewed["copy_count"].as_i64().unwrap() >= 1, "the forks above are counted: {reviewed}");

        // Give the two reviews identical timestamps to exercise the tie across page boundaries.
        {
            use sea_orm::{ActiveValue::Set, EntityTrait};
            use yorishiro::models::template_reviews::{ActiveModel, Entity};

            let original_id: Uuid = review.json::<serde_json::Value>()["review_id"]
                .as_str().unwrap().parse().unwrap();
            let original = Entity::find_by_id(original_id)
                .one(&ctx.db).await.unwrap().unwrap();
            let tied_id = Uuid::from_u128(1);
            // Direct write (a): a review with the original review's timestamp and a chosen ID, which submission cannot produce.
            Entity::insert(ActiveModel {
                id: Set(tied_id),
                template_id: Set(template_id),
                tenant_id: Set(owner.tenant_id),
                rating: Set(4),
                created_at: Set(original.created_at),
                updated_at: Set(original.updated_at),
                ..Default::default()
            }).exec(&ctx.db).await.unwrap();
            for (offset, expected) in [(0, tied_id), (1, original_id)] {
                let response = request
                    .get(&format!("{listing_path}/reviews?limit=1&offset={offset}"))
                    .add_header("Authorization", &foreign_auth)
                    .await;
                response.assert_status_ok();
                let reviews = response.json::<Vec<serde_json::Value>>();
                assert_eq!(reviews.len(), 1);
                assert_eq!(reviews[0]["review_id"], expected.to_string());
            }
        }

        let take_down = request
            .put(&format!("/api/marketplace/{template_id}/visibility"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"visibility": "tenant"}))
            .await;
        assert_eq!(take_down.status_code(), StatusCode::NO_CONTENT);

        let fork_after_takedown = request
            .post(&format!("/api/marketplace/{template_id}/fork"))
            .add_header("Authorization", format!("Bearer {}", forker.api_key))
            .await;
        assert_eq!(
            fork_after_takedown.status_code(),
            404,
            "a template no longer community-visible must not be forkable by another tenant: \
             {:?}",
            fork_after_takedown.text()
        );
    })
    .await;
}

/// A tenant may not set another tenant's template's visibility, or publish a version onto it: ownership is enforced by the service, not the role, and is reported as 404 rather than 403 so a caller that cannot act on a template does not learn it exists from the difference.
#[tokio::test]
async fn another_tenant_cannot_manage_a_template_it_does_not_own() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let mut owner = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        owner.api_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, owner.tenant_id, owner.owner_id)
                .await;
        let mut other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        other.api_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, other.tenant_id, other.owner_id)
                .await;

        let create_template = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"title": "private-one", "definition": note_definition()}))
            .await;
        let template_id: Uuid = create_template.json::<serde_json::Value>()["template_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        let steal_visibility = request
            .put(&format!("/api/marketplace/{template_id}/visibility"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .json(&json!({"visibility": "community"}))
            .await;
        assert_eq!(
            steal_visibility.status_code(),
            404,
            "response: {:?}",
            steal_visibility.text()
        );

        let steal_publish = request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .json(&json!({"definition": note_definition(), "status": "stable"}))
            .await;
        assert_eq!(
            steal_publish.status_code(),
            404,
            "response: {:?}",
            steal_publish.text()
        );
    })
    .await;
}

/// A rating outside 1-5 is rejected before it ever reaches the database.
#[tokio::test]
async fn a_rating_outside_the_range_is_rejected() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let mut owner = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        owner.api_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, owner.tenant_id, owner.owner_id)
                .await;
        let mut reviewer = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        reviewer.api_key = crate::requests::fixtures::issue_tenant_key(
            &ctx,
            reviewer.tenant_id,
            reviewer.owner_id,
        )
        .await;

        let create_template = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"title": "reviewable", "definition": note_definition()}))
            .await;
        let template_id: Uuid = create_template.json::<serde_json::Value>()["template_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        request
            .put(&format!("/api/marketplace/{template_id}/visibility"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"visibility": "community"}))
            .await;
        request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition(), "status": "stable"}))
            .await;

        let bad_review = request
            .post(&format!("/api/marketplace/{template_id}/reviews"))
            .add_header("Authorization", format!("Bearer {}", reviewer.api_key))
            .json(&json!({"rating": 6}))
            .await;
        assert_eq!(
            bad_review.status_code(),
            422,
            "response: {:?}",
            bad_review.text()
        );
    })
    .await;
}

#[tokio::test]
async fn published_source_identity_survives_schema_deletion_and_name_reuse() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    use serde_json::Value;
    use yorishiro::models::_entities::template_versions::{Column, Entity};

    use crate::controllers::mcp::{initialize, mcp_call, tool_result_json};
    use crate::requests::fixtures::issue_tenant_key;

    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let owner = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = issue_tenant_key(&ctx, owner.tenant_id, owner.owner_id).await;
        let auth = format!("Bearer {key}");
        let mut definition = note_definition();
        definition["schema_name"] = json!("Inventory");
        let original_id = create_source_schema(&request, &auth, &definition).await;

        let listing = request
            .post("/api/template-library")
            .add_header("Authorization", &auth)
            .json(&json!({"title":"Inventory", "definition":note_definition()}))
            .await;
        listing.assert_status(StatusCode::CREATED);
        let template_id: Uuid =
            serde_json::from_value(listing.json::<Value>()["template_id"].clone()).unwrap();
        let versions = format!("/api/marketplace/{template_id}/versions");
        assert_source_requires_read_permission(&request, &ctx, &owner, &auth, &versions).await;
        request
            .post(&versions)
            .add_header("Authorization", &auth)
            .json(&json!({"source_schema_name":"inventory", "definition":note_definition()}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let published = request
            .post(&versions)
            .add_header("Authorization", &auth)
            .json(&json!({"source_schema_name":"inventory", "status":"stable"}))
            .await;
        published.assert_status(StatusCode::CREATED);
        let first: Value = published.json();
        assert_eq!(
            first["source"],
            json!({"tenant_id":owner.tenant_id,"schema_name":"Inventory"})
        );
        assert_eq!(first["definition"]["name"], "crm-starter");

        request
            .delete(&format!("/api/schemas/{original_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        definition["name"] = json!("replacement");
        let replacement_id = create_source_schema(&request, &auth, &definition).await;
        assert_ne!(original_id, replacement_id);

        let session = initialize(&request).await;
        let second = mcp_call(
            &request,
            &session,
            &key,
            2,
            "tools/call",
            json!({
                "name":"publish_marketplace_version", "arguments":{
                    "template_id":template_id, "source_schema_name":"Inventory", "status":"stable"
                }
            }),
        )
        .await;
        let second = tool_result_json(&second);
        assert_eq!(second["source"], first["source"]);
        assert_eq!(second["definition"]["name"], "replacement");
        let reread = request
            .get(&format!("{versions}/1"))
            .add_header("Authorization", &auth)
            .await;
        reread.assert_status_ok();
        assert_eq!(reread.json::<Value>(), first);
        let stored = Entity::find()
            .filter(Column::TemplateId.eq(template_id))
            .order_by_asc(Column::Version)
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(
            stored
                .into_iter()
                .map(|row| row.source_schema_id)
                .collect::<Vec<_>>(),
            vec![Some(original_id), Some(replacement_id)]
        );
    })
    .await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn create_source_schema(
    request: &loco_rs::TestServer,
    auth: &str,
    definition: &serde_json::Value,
) -> Uuid {
    let created = request
        .post("/api/schemas")
        .add_header("Authorization", auth)
        .json(definition)
        .await;
    created.assert_status(StatusCode::CREATED);
    serde_json::from_value(created.json::<serde_json::Value>()["schema"]["schema_id"].clone())
        .unwrap()
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn assert_source_requires_read_permission(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
    owner: &TestTenant,
    auth: &str,
    versions: &str,
) {
    use crate::requests::fixtures::{
        create_member, create_policy, issue_tenant_key, policy_document, tenant_yrn,
    };

    let publisher = create_member(request, ctx, owner.tenant_id, "publisher").await;
    let policy_id = create_policy(
        request,
        auth,
        "PublishOnly",
        &policy_document(
            "Allow",
            &["marketplace:PublishMarketplaceVersion"],
            &[tenant_yrn(owner.tenant_id)],
        ),
    )
    .await;
    request
        .put(&format!("/api/users/{}/policies/{policy_id}", publisher.id))
        .add_header("Authorization", auth)
        .await
        .assert_status(StatusCode::NO_CONTENT);
    let key = issue_tenant_key(ctx, owner.tenant_id, publisher.id).await;
    request
        .post(versions)
        .add_header("Authorization", format!("Bearer {key}"))
        .json(&json!({"source_schema_name":"Inventory"}))
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

/// An unlisted template is absent from the marketplace listing but its link still reads, lists versions and forks.
#[tokio::test]
async fn an_unlisted_template_is_reachable_by_link_but_not_listed() {
    if !crate::require_postgres_backend() {
        return;
    }
    crate::requests::boot_multitenant_request(|request, ctx| async move {
        let owner = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let other = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let created = request
            .post("/api/template-library")
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({
                "title": "linked-note",
                "description": "library text",
                "categories": ["library-tag"],
                "definition": note_definition()
            }))
            .await;
        created.assert_status(StatusCode::CREATED);
        let template_id = created.json::<serde_json::Value>()["template_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .post(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"definition": note_definition(), "status": "stable"}))
            .await
            .assert_status(StatusCode::CREATED);
        request
            .put(&format!("/api/marketplace/{template_id}/visibility"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({"visibility": "unlisted"}))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let listed = listings(&request, &other.api_key).await;
        assert!(
            listed
                .iter()
                .all(|template| template["template_id"] != template_id.as_str()),
            "an unlisted template must not be listed: {listed:?}"
        );
        let detail = request
            .get(&format!("/api/marketplace/{template_id}"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await;
        detail.assert_status_ok();
        let detail: serde_json::Value = detail.json();
        assert_eq!(detail["description"], "library text");
        assert_eq!(detail["categories"], json!(["library-tag"]));

        request
            .patch(&format!("/api/template-library/{template_id}"))
            .add_header("Authorization", format!("Bearer {}", owner.api_key))
            .json(&json!({
                "listing_description": "marketplace text",
                "listing_tags": ["marketplace-tag"]
            }))
            .await
            .assert_status_ok();
        let detail = request
            .get(&format!("/api/marketplace/{template_id}"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await;
        detail.assert_status_ok();
        let detail: serde_json::Value = detail.json();
        assert_eq!(detail["description"], "marketplace text");
        assert_eq!(detail["categories"], json!(["marketplace-tag"]));
        let versions: Vec<serde_json::Value> = request
            .get(&format!("/api/marketplace/{template_id}/versions"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await
            .json();
        assert!(
            !versions.is_empty(),
            "a link must reach the published versions"
        );
        request
            .post(&format!("/api/marketplace/{template_id}/fork"))
            .add_header("Authorization", format!("Bearer {}", other.api_key))
            .await
            .assert_status(StatusCode::CREATED);
    })
    .await;
}
