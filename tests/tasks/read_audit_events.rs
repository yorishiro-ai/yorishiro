use loco_rs::task::Vars;

#[tokio::test]
async fn read_audit_events_refuses_a_limit_above_the_list_maximum() {
    use loco_rs::app::Hooks;
    use loco_rs::task::Tasks;
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let mut tasks = Tasks::default();
        yorishiro::App::register_tasks(&mut tasks);
        let run = |limit: &str| {
            let args = Vars::from_args(vec!["tenant_id:none".into(), format!("limit:{limit}")]);
            let (tasks, ctx) = (&tasks, &ctx);
            async move { tasks.run(ctx, "read_audit_events", &args).await }
        };
        run("200").await.unwrap();
        let error = run("201").await.unwrap_err();
        assert!(error.to_string().contains("limit is at most 200"));
    })
    .await;
}

#[tokio::test]
async fn the_operator_reads_rows_no_tenant_owns() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        request
            .get("/api/workspaces")
            .add_header("x-request-id", "no-tenant")
            .await
            .assert_status(axum::http::StatusCode::UNAUTHORIZED);
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        request
            .get("/api/workspaces")
            .add_header("authorization", format!("Bearer {}", tenant.api_key))
            .add_header("x-request-id", "owned")
            .await
            .assert_status_ok();
        // An operator task belongs to no tenant, so it is what the "none" listing must still return.
        let mut tasks = loco_rs::task::Tasks::default();
        <yorishiro::App as loco_rs::app::Hooks>::register_tasks(&mut tasks);
        tasks
            .run(
                &ctx,
                "read_audit_events",
                &Vars::from_args(vec!["tenant_id:none".into()]),
            )
            .await
            .unwrap();
        let rows = yorishiro::tasks::read_audit_events::rows(&ctx.db, "none", 200, None)
            .await
            .unwrap();
        assert_ne!(rows.len(), 0);
        assert!(rows.iter().all(|row| row.tenant_id.is_none()));
        assert!(!rows.iter().any(|row| row.request_id == "no-tenant"));
        let owned = yorishiro::tasks::read_audit_events::rows(
            &ctx.db,
            &tenant.tenant_id.to_string(),
            50,
            None,
        )
        .await
        .unwrap();
        assert!(owned.iter().any(|row| row.request_id == "owned"));
        assert!(
            owned
                .iter()
                .all(|row| row.tenant_id == Some(tenant.tenant_id))
        );
        let older = yorishiro::tasks::read_audit_events::rows(
            &ctx.db,
            &tenant.tenant_id.to_string(),
            200,
            Some(owned[0].id),
        )
        .await
        .unwrap();
        assert_eq!(older.len(), owned.len() - 1);
        assert!(older.iter().all(|row| row.id != owned[0].id));
        assert!(
            yorishiro::tasks::read_audit_events::rows(&ctx.db, "x", 1, None)
                .await
                .is_err()
        );
    })
    .await;
}
