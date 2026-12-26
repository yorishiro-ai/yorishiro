//! Licence key verification for the enterprise features under `ee/`.
//!
//! The key is an RS256-signed JWT.
//! The matching public key is compiled into the binary, so verification needs no network and no configuration beyond the key itself (`YORISHIRO_LICENSE_KEY`).
//!
//! **This check is removable.** The verifying code ships in source form, so anyone can delete these lines and rebuild.
//! That is deliberate: the protection is `ee/LICENSE`, which makes using such a build a licence violation, not this function.
//! Do not add obfuscation here under the impression it changes that.
//!
//! No key means the enterprise features are disabled, never that the process refuses to start: a deployment that only wants the free half must keep working with no licence configured at all.

use crate::YorishiroError;
use crate::edition::ee::data::plan::Plan;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The public half of the signing key, compiled in.
/// Rotating it means replacing this file and cutting a release; keys signed by the previous private key stop verifying at that point.
const PUBLIC_KEY_PEM: &[u8] = include_bytes!("../../keys/licence-public.pem");

/// What a licence key asserts.
///
/// `plan` is recorded and logged; when plan policy is enabled it selects the plan (quotas, queue concurrency). Every valid, unexpired key unlocks every enterprise feature.
#[derive(Clone, Serialize, Deserialize)]
pub struct LicenceClaims {
    /// Who the licence was issued to.
    /// Free-form, and routinely an email address, so it is deliberately not logged, see `from_config`.
    pub sub: String,
    pub plan: String,
    /// Expiry, as a Unix timestamp.
    /// Checked at verification *and* again at each gate, so a key that lapses while the process runs stops working without a restart.
    pub exp: i64,
}

/// Verifies a licence key against a PEM-encoded RSA public key.
///
/// Split from `LicenceState::from_config` so tests can verify against their own key rather than the compiled-in one.
/// Failures are logged in detail, unlike OAuth token failures: the caller here is an operator debugging a key they hold, not an untrusted client whose probing should not be helped along.
pub fn verify(token: &str, public_key_pem: &[u8]) -> Result<LicenceClaims, YorishiroError> {
    let key = DecodingKey::from_rsa_pem(public_key_pem).map_err(|err| {
        YorishiroError::Internal(
            format!("licence public key is not a usable RSA PEM: {err}").into(),
        )
    })?;

    // Pin RS256 to prevent algorithm confusion.
    let mut validation = Validation::new(Algorithm::RS256);
    // The key is issued by us for us; there is no issuer or audience to distinguish.
    validation.validate_aud = false;
    validation.required_spec_claims.clear();
    validation.set_required_spec_claims(&["exp"]);

    let data = decode::<LicenceClaims>(token, &key, &validation).map_err(|err| {
        tracing::warn!(error = %err, "licence key failed verification");
        YorishiroError::Unauthenticated
    })?;

    Ok(data.claims)
}

/// The licence a running process holds, resolved once at startup.
///
/// Verification happens at startup so a malformed key is reported then rather than on the first request that needs it.
/// Expiry is *not* frozen at startup: [`Self::is_active`] compares against the current time, so a long-running process stops serving enterprise features when the key lapses.
#[derive(Clone, Default)]
pub struct LicenceState {
    claims: Option<LicenceClaims>,
}

impl LicenceState {
    /// Reads `initializers.licence_key` and verifies it against the compiled-in public key.
    ///
    /// An absent, empty or invalid key all yield an unlicensed state rather than aborting startup: refusing to boot would take down the free half over an enterprise-feature misconfiguration.
    /// An invalid one is logged at `warn`, since it almost certainly means someone expected enterprise features to be on.
    pub(crate) fn from_config(config: &loco_rs::config::Config) -> Self {
        let token = config
            .initializers
            .as_ref()
            .and_then(|values| values.get("licence_key"));
        let token = match token {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(token)) => Some(token.as_str()),
            Some(_) => {
                tracing::warn!(
                    "invalid initializers.licence_key: features that require a licence are unavailable"
                );
                return Self::default();
            }
        };
        let Some(token) = token.filter(|value| !value.is_empty()) else {
            tracing::info!(
                "no licence key configured: features that require a licence are unavailable"
            );
            return Self::default();
        };

        if let Ok(claims) = verify(token, PUBLIC_KEY_PEM) {
            // Omit `sub` because it may contain personal information.
            tracing::info!(
                plan = %claims.plan,
                expires_at = claims.exp,
                "licence key accepted"
            );
            Self {
                claims: Some(claims),
            }
        } else {
            tracing::warn!(
                "licence key does not verify: features that require a licence are unavailable"
            );
            Self::default()
        }
    }

    /// Builds a state directly from claims, for tests and for a caller that verified elsewhere.
    #[must_use]
    pub const fn licensed(claims: LicenceClaims) -> Self {
        Self {
            claims: Some(claims),
        }
    }

    /// Whether enterprise features are currently unlocked: a verified key that has not yet expired.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.is_active_at(crate::data::time::now().timestamp())
    }

    /// The pure fold [`Self::is_active`] wraps, so expiry is testable without waiting for a clock or mocking one.
    #[must_use]
    pub fn is_active_at(&self, now: i64) -> bool {
        self.claims.as_ref().is_some_and(|c| c.exp > now)
    }

    /// Returns the plan from an active licence, if one is present.
    /// An expired or absent licence deliberately falls through to billing/default policy.
    pub fn active_plan_at(&self, now: i64) -> Option<Plan> {
        let claims = self.claims.as_ref().filter(|claims| claims.exp > now)?;
        match Plan::from_db_str(&claims.plan) {
            Ok(plan) => Some(plan),
            Err(error) => {
                tracing::warn!(error = %error, "active licence has an unknown plan; using billing/default queue policy");
                None
            }
        }
    }
}

/// Whether enterprise behaviour applies right now.
/// Every enterprise contribution asks at the time it acts, so expiry takes effect without a restart.
pub(crate) fn is_active(ctx: &loco_rs::app::AppContext) -> bool {
    active_in(&ctx.shared_store)
}

/// [`is_active`] for a seam that is handed no context.
/// Such a seam is itself a value of the shared store, so it keeps a weak reference to it.
pub(crate) fn active_in_weak(store: &std::sync::Weak<loco_rs::app::SharedStore>) -> bool {
    store.upgrade().is_some_and(|store| active_in(&store))
}

fn active_in(store: &loco_rs::app::SharedStore) -> bool {
    store
        .get::<Arc<LicenceState>>()
        .is_some_and(|state| state.is_active())
}

pub(crate) fn require_active(ctx: &loco_rs::app::AppContext) -> Result<(), YorishiroError> {
    if is_active(ctx) {
        return Ok(());
    }
    Err(YorishiroError::not_found(
        "this feature requires a licence key (set YORISHIRO_LICENSE_KEY)",
    ))
}

pub(crate) async fn licence_gate(
    axum::extract::State(ctx): axum::extract::State<loco_rs::app::AppContext>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    match require_active(&ctx) {
        Ok(()) => next.run(request).await,
        Err(error) => crate::controllers::error::ApiError(error).into_response(),
    }
}
