//! Provisions an OAuth user and tenant together on first login without creating a workspace.
//!
//! The OAuth-specific lookup and insert live in `ee::models::user_users`, since the base model knows nothing about `oauth_provider` and `oauth_subject_id`.

use crate::error::{ResultExt, YorishiroError};
use crate::models::tenant_memberships;
use crate::models::{tenancy, tenant_tenants};
use sea_orm::{DatabaseConnection, DatabaseTransaction};
use uuid::Uuid;

use super::{adopt_identity_without_issuer, create_oauth_user, find_by_oauth_identity};

/// Finds the user for `(provider, subject_id)` or creates a new tenant with that user as its root.
///
/// `email` is required: a provider that omits it fails with `ValidationFailed`.
///
/// The new tenant is named after the email's local part.
/// The identity lock serializes concurrent first logins, and the transaction keeps account creation and membership atomic.
///
/// The configured tenant limit is enforced here too, so auto-provisioning through SSO cannot bypass a deployment's tenant cap.
/// New tenants use the base model's backend constraints and tenant-count lock as well as this identity lock.
pub async fn find_or_create(
    db: &DatabaseConnection,
    provider: &str,
    subject_id: &str,
    email: Option<&str>,
    display_name: Option<&str>,
    max_tenants: Option<i32>,
) -> Result<Uuid, YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    let user_id = provision(&txn, provider, subject_id, email, display_name, max_tenants).await?;
    txn.commit().await.internal()?;
    Ok(user_id)
}

async fn provision(
    conn: &DatabaseTransaction,
    provider: &str,
    subject_id: &str,
    email: Option<&str>,
    display_name: Option<&str>,
    max_tenants: Option<i32>,
) -> Result<Uuid, YorishiroError> {
    crate::db::lock_for_update(conn, &identity_lock_key(provider, subject_id))
        .await
        .internal()?;

    if let Some(existing) = find_by_oauth_identity(conn, provider, subject_id).await? {
        return Ok(existing);
    }
    if let Some(user_id) = adopt_identity_without_issuer(conn, provider, subject_id, email).await? {
        return Ok(user_id);
    }

    let email = email.ok_or_else(|| {
        YorishiroError::invalid_input(
            "the identity provider did not return an email claim",
            "this OAuth provider/app registration must be configured to release the 'email' \
               claim",
        )
    })?;

    let email = &crate::models::user_users::normalize_email(email);
    crate::models::user_users::validate_email(email)?;

    let user_id = create_oauth_user(conn, email, display_name, provider, subject_id).await?;

    let tenant_name = tenant_name_from_email(email);
    let tenant = tenant_tenants::create_tenant(conn, &tenant_name, max_tenants).await?;
    tenant_memberships::add_member_in_transaction(conn, tenant.id, user_id).await?;
    tenancy::assign_initial_root(conn, tenant.id, user_id).await?;

    Ok(user_id)
}

/// A deterministic key for `lock_for_update`, one per `(provider, subject_id)` pair.
fn identity_lock_key(provider: &str, subject_id: &str) -> String {
    format!("oauth:{provider}:{subject_id}")
}

fn tenant_name_from_email(email: &str) -> String {
    email.split('@').next().unwrap_or(email).to_string()
}
