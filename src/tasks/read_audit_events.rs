use loco_rs::prelude::*;
use loco_rs::task::Vars;
use sea_orm::DatabaseConnection;

pub struct ReadAuditEvents;

#[async_trait]
impl Task for ReadAuditEvents {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "read_audit_events".into(),
            detail: "Print API trail rows as JSON lines: tenant_id:<uuid|none> [limit:<n>] [before:<api_event_id>]; newest first, at most 200 per run, and before continues with older rows; reads rows of retired tenants and rows no tenant owns".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &Vars) -> Result<()> {
        let limit = vars
            .cli
            .get("limit")
            .map_or(Ok(100), |raw| raw.parse::<u64>())
            .map_err(|_| Error::Message("limit is not a number".into()))?;
        let max = 200;
        if limit > max {
            return Err(Error::Message(format!("limit is at most {max}")));
        }
        let before = vars
            .cli
            .get("before")
            .map(|raw| raw.parse::<Uuid>())
            .transpose()
            .map_err(|_| Error::Message("before is not an api_event_id".into()))?;
        for row in rows(&ctx.db, vars.cli_arg("tenant_id")?, limit, before).await? {
            println!(
                "{}",
                serde_json::to_string(&crate::dtos::iam::ApiEventRecord::from(row))?
            );
        }
        Ok(())
    }
}

/// The newest trail rows of one tenant, or of no tenant when `scope` is `none`, older than `before` when given.
pub async fn rows(
    db: &DatabaseConnection,
    scope: &str,
    limit: u64,
    before: Option<Uuid>,
) -> Result<Vec<crate::models::api_events::Model>> {
    let tenant_id = if scope == "none" {
        None
    } else {
        Some(
            scope
                .parse::<Uuid>()
                .map_err(|_| Error::Message("tenant_id is a UUID or none".into()))?,
        )
    };
    crate::models::api_events::Model::list_for_operator(db, tenant_id, limit, before)
        .await
        .map_err(Error::wrap)
}
