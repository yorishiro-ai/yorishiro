//! Which actions must serialize with a tenant's IAM evaluations.

use yorishiro::models::iam::policy::{AccessLevel, Action};

/// `require_iam_action` takes the tenant's exclusive lock only for an action that changes the tenant.
/// The lock must come before the evaluation's shared hold, because a shared hold cannot be upgraded: two concurrent permission changes would otherwise wait on each other.
#[test]
fn every_permissions_change_holds_the_tenant_lock() {
    let escaped: Vec<&str> = Action::ALL
        .iter()
        .filter(|action| action.access_level() == AccessLevel::PermissionsManagement)
        .filter(|action| !action.changes_tenant())
        .map(|action| action.name())
        .collect();
    assert!(
        escaped.is_empty(),
        "an action that manages permissions must take the tenant lock before it evaluates anything: {escaped:?}"
    );
}

/// Reading a tenant's permissions is an ordinary evaluation: it must not become a tenant-wide change.
#[test]
fn listing_and_reading_do_not_hold_the_tenant_lock() {
    for action in Action::ALL {
        if matches!(action.access_level(), AccessLevel::List | AccessLevel::Read) {
            assert!(
                !action.changes_tenant(),
                "{} reads, so it must not exclude other evaluations",
                action.name()
            );
        }
    }
}
