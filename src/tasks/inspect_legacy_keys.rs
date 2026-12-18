use loco_rs::prelude::*;

pub(crate) struct InspectLegacyKeys;

#[async_trait]
impl Task for InspectLegacyKeys {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "inspect_legacy_keys".to_string(),
            detail: "Read-only list of the `ysr_` keys that still authenticate, one JSON line each, with when each last signed in".to_string(),
        }
    }

    async fn run(&self, app_context: &AppContext, _vars: &task::Vars) -> Result<()> {
        for key in crate::models::access_keys::Entity::legacy_inventory(&app_context.db).await? {
            println!("{}", serde_json::to_string(&key)?);
        }
        Ok(())
    }
}
