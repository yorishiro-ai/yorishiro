//! Installs the master key that encrypts credential secrets at rest.

use loco_rs::app::AppContext;

pub(crate) fn install(ctx: &AppContext) -> loco_rs::Result<()> {
    let settings = crate::data::settings::configured(ctx)?;
    if let Some(key) = settings
        .credentials
        .secret_key
        .as_deref()
        .filter(|key| !key.is_empty())
    {
        crate::models::access_keys::secret::install(key)?;
    }
    Ok(())
}
