//! The managed policies every tenant can attach, covering the whole product, each service and the workspace roles.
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
pub(crate) const VIEW_ONLY_ACCESS: &str = "ViewOnlyAccess";
pub(crate) const IAM_ADMIN_ACCESS: &str = "IamAdminAccess";
pub(crate) const AUDIT_READ_ACCESS: &str = "AuditReadAccess";
pub(crate) const WORKSPACE_ADMIN_ACCESS: &str = "WorkspaceAdminAccess";
pub(crate) const WORKSPACE_VIEWER_ACCESS: &str = "WorkspaceViewerAccess";
pub(crate) const WORKSPACE_CONTRIBUTOR_ACCESS: &str = "WorkspaceContributorAccess";
pub(crate) const TEMPLATE_AUTHOR_ACCESS: &str = "TemplateAuthorAccess";
pub(crate) const MARKETPLACE_PUBLISHER_ACCESS: &str = "MarketplacePublisherAccess";
pub(crate) const COMPUTE_OPERATOR_ACCESS: &str = "ComputeOperatorAccess";

pub(crate) const MANAGED_POLICY_NAMES: [&str; 12] = [
    ADMINISTRATOR_ACCESS,
    POWER_USER_ACCESS,
    READ_ONLY_ACCESS,
    VIEW_ONLY_ACCESS,
    IAM_ADMIN_ACCESS,
    AUDIT_READ_ACCESS,
    WORKSPACE_ADMIN_ACCESS,
    WORKSPACE_VIEWER_ACCESS,
    WORKSPACE_CONTRIBUTOR_ACCESS,
    TEMPLATE_AUTHOR_ACCESS,
    MARKETPLACE_PUBLISHER_ACCESS,
    COMPUTE_OPERATOR_ACCESS,
];

/// Fixed policy and version IDs shared by every tenant.
/// Assign a new version ID when a document changes.
const MANAGED_POLICY_IDS: [(&str, Uuid, Uuid); 12] = [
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
        uuid::uuid!("21a863d2-e3e6-4fea-a6f8-22cb49cb0da8"),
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
    (
        VIEW_ONLY_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0006),
        uuid::uuid!("982c94fd-543b-45c8-909b-6834273ff407"),
    ),
    (
        IAM_ADMIN_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0007),
        uuid::uuid!("20873f18-6fc3-4d80-b44d-a48fad824b79"),
    ),
    (
        AUDIT_READ_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0008),
        uuid::uuid!("c63b8beb-3418-40af-9fc0-3000eb282674"),
    ),
    (
        WORKSPACE_ADMIN_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0009),
        uuid::uuid!("ac7dd983-fe0c-4fcb-bb49-7e2104de2e9f"),
    ),
    (
        TEMPLATE_AUTHOR_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_000a),
        uuid::uuid!("34197e89-f5f2-4cff-9f0c-792c30e0664f"),
    ),
    (
        MARKETPLACE_PUBLISHER_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_000b),
        uuid::uuid!("d9b3b568-915d-4e4b-80af-4ebf19e09c85"),
    ),
    (
        COMPUTE_OPERATOR_ACCESS,
        Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_000c),
        uuid::uuid!("785a1c6a-862c-4c73-ac03-e9f909f231b3"),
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

/// The qualified names of the actions the predicate selects.
fn qualified_actions(predicate: impl Fn(&Action) -> bool) -> Vec<String> {
    Action::ALL
        .iter()
        .filter(|action| predicate(action))
        .map(|action| action.qualified())
        .collect()
}

/// Whether a new policy name matches a managed policy name, ignoring case.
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
    let statement = managed_statement(name)?;
    Some(json!({"Version": VERSION, "Statement": [statement]}))
}

/// The single statement of a managed policy, or `None` when `name` is not one.
fn managed_statement(name: &str) -> Option<serde_json::Value> {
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
        READ_ONLY_ACCESS => json!({
            "Effect": "Allow",
            "Action": qualified_actions(|action| action.is_read_only()),
            "Resource": "*",
        }),
        WORKSPACE_VIEWER_ACCESS => json!({
            "Effect": "Allow",
            "Action": qualified_actions(|action| {
                WORKSPACE_DATA_SERVICES.contains(&action.service()) && action.is_read_only()
            }),
            "Resource": "*",
        }),
        WORKSPACE_CONTRIBUTOR_ACCESS => json!({
            "Effect": "Allow",
            "Action": qualified_actions(|action| match action.service() {
                Service::Workspace => action.is_read_only(),
                service => WORKSPACE_DATA_SERVICES.contains(&service),
            }),
            "Resource": "*",
        }),
        VIEW_ONLY_ACCESS => json!({
            "Effect": "Allow",
            "Action": qualified_actions(|action| action.access_level() == AccessLevel::List),
            "Resource": "*",
        }),
        IAM_ADMIN_ACCESS => json!({
            "Effect": "Allow",
            "Action": format!("{}:*", Service::Iam.prefix()),
            "Resource": "*",
        }),
        AUDIT_READ_ACCESS => json!({
            "Effect": "Allow",
            "Action": format!("{}:*", Service::Audit.prefix()),
            "Resource": "*",
        }),
        WORKSPACE_ADMIN_ACCESS => json!({
            "Effect": "Allow",
            "Action": qualified_actions(|action| match action.service() {
                Service::Workspace | Service::Schema | Service::Entity | Service::Migration => true,
                Service::Compute => matches!(
                    *action,
                    Action::ClaimComputeChunk
                        | Action::CompleteComputeChunk
                        | Action::CreateComputeChunk
                ),
                _ => false,
            }),
            "Resource": "*",
        }),
        TEMPLATE_AUTHOR_ACCESS => json!({
            "Effect": "Allow",
            "Action": qualified_actions(|action| {
                action.service() == Service::Template
                    || (action.service() == Service::Marketplace && action.is_read_only())
            }),
            "Resource": "*",
        }),
        MARKETPLACE_PUBLISHER_ACCESS => json!({
            "Effect": "Allow",
            "Action": format!("{}:*", Service::Marketplace.prefix()),
            "Resource": "*",
        }),
        COMPUTE_OPERATOR_ACCESS => json!({
            "Effect": "Allow",
            "Action": format!("{}:*", Service::Compute.prefix()),
            "Resource": "*",
        }),
        _ => return None,
    };
    Some(statement)
}

/// The parsed policy of a managed id, or `None` when `id` is not one.
pub(crate) fn managed_policy(id: Uuid, tenant_id: Uuid) -> Result<Option<Policy>, YorishiroError> {
    let Some(document) = managed_policy_name(id).and_then(managed_document) else {
        return Ok(None);
    };
    let rendered = serde_json::to_string(&document).internal()?;
    Policy::parse_generated(&rendered, tenant_id).map(Some)
}
