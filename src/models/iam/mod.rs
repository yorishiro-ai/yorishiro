//! Cross-table authorization, built-in policies and policy documents.

pub mod access;
pub mod builtin;
pub(crate) mod names;
pub mod policy;
pub mod session;
pub(crate) mod users;

pub(crate) const MAX_MANAGED_POLICY_ATTACHMENTS: u64 = 10;
