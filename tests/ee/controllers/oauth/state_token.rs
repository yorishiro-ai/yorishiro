use yorishiro::edition::ee::controllers::oauth::state_token::*;

const KEY: &[u8] = b"a signing key";
const TENANT: uuid::Uuid = uuid::Uuid::from_u128(7);

#[test]
fn issued_state_verifies_and_the_csrf_hash_matches_the_cookie() {
    let issued = issue_at(KEY, TENANT, 1_700_000_000);
    assert_eq!(issued.csrf_cookie_value.len(), 22);
    assert!(
        issued
            .csrf_cookie_value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
    );
    let pkce_verifier = issued.state.split('.').nth(3).unwrap();
    assert_eq!(pkce_verifier.len(), 43);
    assert!(
        pkce_verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
    );
    assert_ne!(issued.state, issue_at(KEY, TENANT, 1_700_000_000).state);
    let verified =
        verify_at(KEY, &issued.state, 1_700_000_000).expect("a freshly issued state must verify");
    assert_eq!(verified.tenant_id, TENANT);
    assert_eq!(
        verified.csrf_hash,
        hash_csrf_cookie(&issued.csrf_cookie_value)
    );
}

#[test]
fn verify_rejects_a_wrong_signing_key() {
    let issued = issue_at(KEY, TENANT, 1_700_000_000);
    assert!(verify_at(b"a different key", &issued.state, 1_700_000_000).is_none());
}

#[test]
fn verify_rejects_a_tampered_payload() {
    let issued = issue_at(KEY, TENANT, 1_700_000_000);
    let mut parts: Vec<&str> = issued.state.split('.').collect();
    let last_payload_part = parts[3].to_string();
    let mut tampered_part = last_payload_part;
    tampered_part.push('x');
    parts[3] = &tampered_part;
    let tampered = parts.join(".");

    assert!(verify_at(KEY, &tampered, 1_700_000_000).is_none());
}

#[test]
fn verify_rejects_another_tenant_in_place_of_the_signed_one() {
    let issued = issue_at(KEY, TENANT, 1_700_000_000);
    let other = uuid::Uuid::from_u128(8).to_string();
    let tampered = issued.state.replace(&TENANT.to_string(), &other);

    assert!(verify_at(KEY, &tampered, 1_700_000_000).is_none());
}

#[test]
fn verify_rejects_a_malformed_state() {
    assert!(verify(KEY, "not.enough.parts").is_none());
    assert!(verify(KEY, "").is_none());
}

#[test]
fn verify_rejects_an_expired_state() {
    let now = 1_700_000_000;
    let issued_at = now - STATE_TTL_SECS - 1;
    let state = issue_at(KEY, TENANT, issued_at).state;

    assert!(verify_at(KEY, &state, now).is_none());
}

#[test]
fn verify_accepts_the_expiry_and_future_skew_boundaries() {
    let now = 1_700_000_000;
    for issued_at in [now - STATE_TTL_SECS, now + 5] {
        let state = issue_at(KEY, TENANT, issued_at).state;

        assert!(verify_at(KEY, &state, now).is_some());
    }
}

#[test]
fn verify_rejects_a_state_outside_the_future_skew_boundary() {
    let now = 1_700_000_000;
    let issued_at = now + 6;
    let state = issue_at(KEY, TENANT, issued_at).state;

    assert!(verify_at(KEY, &state, now).is_none());
}

#[test]
fn verify_handles_extreme_timestamps_without_overflow() {
    for (issued_at, now) in [(i64::MIN, i64::MAX), (i64::MAX, i64::MIN)] {
        let state = issue_at(KEY, TENANT, issued_at).state;

        assert!(verify_at(KEY, &state, now).is_none());
    }
}
