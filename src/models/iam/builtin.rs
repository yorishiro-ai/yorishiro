//! The managed policies every tenant can attach: `AdministratorAccess`, `PowerUserAccess` and `ReadOnlyAccess`.
//!
//! The product defines their documents in code, so a release that adds an action updates them everywhere at once.
//! A managed policy has no row: it has a fixed id and one virtual version generated from the code, and evaluation uses that version.
//! A managed policy cannot be created, versioned or deleted by a tenant.

use serde_json::json;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::iam::policy::{AccessLevel, Action, Policy, Service, VERSION};

pub(crate) const ADMINISTRATOR_ACCESS: &str = "AdministratorAccess";
pub(crate) const POWER_USER_ACCESS: &str = "PowerUserAccess";
pub(crate) const READ_ONLY_ACCESS: &str = "ReadOnlyAccess";
pub(crate) const WORKSPACE_VIEWER_ACCESS: &str = "WorkspaceViewerAccess";
pub(crate) const WORKSPACE_CONTRIBUTOR_ACCESS: &str = "WorkspaceContributorAccess";

pub(crate) const MANAGED_POLICY_NAMES: [&str; 5] = [
    ADMINISTRATOR_ACCESS,
    POWER_USER_ACCESS,
    READ_ONLY_ACCESS,
    WORKSPACE_VIEWER_ACCESS,
    WORKSPACE_CONTRIBUTOR_ACCESS,
];

/// Fixed policy and version IDs shared by every tenant.
/// Assign a new version ID when a document changes.
const MANAGED_POLICY_IDS: [(&str, Uuid, Uuid); 5] = [
    (
        ADMINISTRATOR_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0001),
        uuid::uuid!("6d170518-34d5-472d-9614-a12be1ce70cf"),
    ),
    (
        POWER_USER_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0002),
        uuid::uuid!("319f2f39-9ac7-4acd-a8e7-eb3f027bc4a0"),
    ),
    (
        READ_ONLY_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0003),
        uuid::uuid!("546ea7f5-b7ee-4670-8549-f7fe6bfe806e"),
    ),
    (
        WORKSPACE_VIEWER_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0004),
        uuid::uuid!("95d8ed2a-9df8-4819-a778-ac70261ff539"),
    ),
    (
        WORKSPACE_CONTRIBUTOR_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0005),
        uuid::uuid!("f0e271a3-f0f8-4852-b44f-21fd0f9381d9"),
    ),
];

/// The id a managed policy is attached and referred to by.
#[must_use]
pub fn managed_policy_id(name: &str) -> Option<Uuid> {
    MANAGED_POLICY_IDS
        .iter()
        .find(|(managed, _, _)| *managed == name)
        .map(|(_, id, _)| *id)
}

/// The id of the managed `AdministratorAccess`.
pub(crate) const fn administrator_access_id() -> Uuid {
    MANAGED_POLICY_IDS[0].1
}

pub(crate) fn managed_policy_name(id: Uuid) -> Option<&'static str> {
    managed_policy_version(id).map(|(name, _)| name)
}

pub(crate) fn managed_policy_version(id: Uuid) -> Option<(&'static str, Uuid)> {
    MANAGED_POLICY_IDS
        .iter()
        .find(|(_, managed, _)| *managed == id)
        .map(|(name, _, version)| (*name, *version))
}

/// The services that act on the data of a workspace.
///
/// A managed policy applies to every workspace; to limit a user to one, create a policy with the same actions and the workspace YRN as its resource.
const WORKSPACE_DATA_SERVICES: [Service; 4] = [
    Service::Workspace,
    Service::Schema,
    Service::Entity,
    Service::Migration,
];

/// Whether a new policy name collides with a managed one; names compare ignoring case, as AWS does.
pub(crate) fn is_managed_policy_name(name: &str) -> bool {
    MANAGED_POLICY_NAMES
        .iter()
        .any(|managed| managed.eq_ignore_ascii_case(name))
}

/// Whether the id is a managed policy's. Identity is by id, so a stored policy that happens to carry a managed name is never treated as managed.
pub(crate) fn is_managed_policy_id(id: Uuid) -> bool {
    managed_policy_name(id).is_some()
}

/// The YRN a policy is attached and referred to by; a managed policy has an empty tenant field.
pub(crate) fn policy_yrn(tenant_id: Uuid, id: Uuid, name: &str) -> String {
    if is_managed_policy_id(id) {
        format!("yrn:iam::policy/{name}")
    } else {
        format!("yrn:iam:{tenant_id}:policy/{name}")
    }
}

/// The document of a managed policy, or `None` when `name` is not one.
pub(crate) fn managed_document(name: &str) -> Option<serde_json::Value> {
    let statement = match name {
        ADMINISTRATOR_ACCESS => {
            json!({"Effect": "Allow", "Action": "*", "Resource": "*"})
        }
        POWER_USER_ACCESS => json!({
            "Effect": "Allow",
            "NotAction": [
                format!("{}:*", Service::Iam.prefix()),
                format!("{}:*", Service::Tenant.prefix()),
            ],
            "Resource": "*",
        }),
        READ_ONLY_ACCESS => {
            let reads: Vec<String> = Action::ALL
                .iter()
                .filter(|action| {
                    matches!(action.access_level(), AccessLevel::List | AccessLevel::Read)
                })
                .map(|action| action.qualified())
                .collect();
            json!({"Effect": "Allow", "Action": reads, "Resource": "*"})
        }
        WORKSPACE_VIEWER_ACCESS => {
            let reads: Vec<String> = Action::ALL
                .iter()
                .filter(|action| {
                    WORKSPACE_DATA_SERVICES.contains(&action.service())
                        && matches!(action.access_level(), AccessLevel::List | AccessLevel::Read)
                })
                .map(|action| action.qualified())
                .collect();
            json!({"Effect": "Allow", "Action": reads, "Resource": "*"})
        }
        WORKSPACE_CONTRIBUTOR_ACCESS => {
            let work: Vec<String> = Action::ALL
                .iter()
                .filter(|action| match action.service() {
                    Service::Workspace => {
                        matches!(action.access_level(), AccessLevel::List | AccessLevel::Read)
                    }
                    service => WORKSPACE_DATA_SERVICES.contains(&service),
                })
                .map(|action| action.qualified())
                .collect();
            json!({"Effect": "Allow", "Action": work, "Resource": "*"})
        }
        _ => return None,
    };
    Some(json!({"Version": VERSION, "Statement": [statement]}))
}

/// The parsed policy of a managed id, or `None` when `id` is not one.
pub(crate) fn managed_policy(id: Uuid, tenant_id: Uuid) -> Result<Option<Policy>, YorishiroError> {
    let Some(document) = managed_policy_name(id).and_then(managed_document) else {
        return Ok(None);
    };
    let rendered = serde_json::to_string(&document).internal()?;
    Policy::parse_generated(&rendered, tenant_id).map(Some)
}
