//! AWS Signature Version 4 verification for REST requests.
//!
//! The client signs with the secret it was issued, and the server recomputes
//! the signature from the stored ciphertext's plaintext. Only the headers the
//! client lists in `SignedHeaders` are covered, and `host` must be one of them.

use std::fmt::Write;

use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::error::YorishiroError;

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// Requests outside this window are rejected, as in AWS (15 minutes).
const MAX_CLOCK_SKEW_SECONDS: i64 = 15 * 60;

/// The parts of a request that a signature covers.
pub(crate) struct SignedRequest<'a> {
    pub method: &'a str,
    pub uri: &'a axum::http::Uri,
    pub headers: &'a [(String, String)],
}

/// A parsed `AWS4-HMAC-SHA256` Authorization header.
pub(crate) struct Authorization<'a> {
    pub access_key_id: &'a str,
    /// `date/region/service/aws4_request`.
    scope: &'a str,
    signed_headers: Vec<&'a str>,
    signature: &'a str,
}

impl<'a> Authorization<'a> {
    /// The date in the credential scope (`YYYYMMDD`).
    fn scope_date(&self) -> &'a str {
        self.scope.split('/').next().unwrap_or_default()
    }

    /// Whether the signature covers this header.
    pub(crate) fn covers(&self, name: &str) -> bool {
        self.signed_headers.contains(&name)
    }
}

const fn unauthenticated() -> YorishiroError {
    YorishiroError::Unauthenticated
}

fn invalid(message: &str) -> YorishiroError {
    tracing::debug!(message, "sigv4 request rejected");
    unauthenticated()
}

/// Parses the header value after the `AWS4-HMAC-SHA256` scheme.
pub(crate) fn parse(header: &str) -> Result<Authorization<'_>, YorishiroError> {
    let rest = header
        .strip_prefix(ALGORITHM)
        .and_then(|rest| rest.strip_prefix(' '))
        .ok_or_else(|| invalid("unsupported authorization scheme"))?;
    let (mut access_key_id, mut scope, mut signed_headers, mut signature) =
        (None, None, None, None);
    for field in rest.split(',') {
        let (name, value) = field
            .trim()
            .split_once('=')
            .ok_or_else(|| invalid("malformed authorization field"))?;
        match name {
            "Credential" => {
                let (id, scope_value) = value
                    .split_once('/')
                    .ok_or_else(|| invalid("malformed credential"))?;
                access_key_id = Some(id);
                scope = Some(scope_value);
            }
            "SignedHeaders" => signed_headers = Some(value.split(';').collect::<Vec<_>>()),
            "Signature" => signature = Some(value),
            _ => return Err(invalid("unknown authorization field")),
        }
    }
    let access_key_id = access_key_id.ok_or_else(|| invalid("missing credential"))?;
    let scope = scope.ok_or_else(|| invalid("missing scope"))?;
    let signed_headers = signed_headers.ok_or_else(|| invalid("missing signed headers"))?;
    let signature = signature.ok_or_else(|| invalid("missing signature"))?;
    if access_key_id.is_empty()
        || scope.split('/').count() != 4
        || signed_headers.is_empty()
        || !signed_headers
            .iter()
            .all(|name| name == &name.to_ascii_lowercase())
        || signature.len() != 64
        || !signature.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid("malformed signature"));
    }
    Ok(Authorization {
        access_key_id,
        scope,
        signed_headers,
        signature,
    })
}

/// Recomputes the signature from the request and the credential's secret.
pub(crate) fn verify(
    authorization: &Authorization<'_>,
    request: &SignedRequest<'_>,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<(), YorishiroError> {
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let timestamp = header("x-amz-date").ok_or_else(|| invalid("missing x-amz-date"))?;
    let signed_at = chrono::NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%SZ")
        .map_err(|_| invalid("malformed x-amz-date"))?
        .and_utc();
    if (now - signed_at).num_seconds().abs() > MAX_CLOCK_SKEW_SECONDS {
        return Err(invalid("the request time is outside the allowed window"));
    }
    if authorization.scope_date() != &timestamp[..8] {
        return Err(invalid("the scope date does not match the request date"));
    }
    let payload_hash =
        header("x-amz-content-sha256").ok_or_else(|| invalid("missing x-amz-content-sha256"))?;
    if !authorization.signed_headers.contains(&"host") {
        return Err(invalid("the host header must be signed"));
    }

    let mut canonical_headers = String::new();
    for name in &authorization.signed_headers {
        let mut values: Vec<String> = Vec::new();
        for (header, value) in request.headers {
            if header.eq_ignore_ascii_case(name) {
                values.push(value.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        if values.is_empty() {
            return Err(invalid("a signed header is missing from the request"));
        }
        let _ = writeln!(canonical_headers, "{name}:{}", values.join(","));
    }
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        request.method,
        canonical_uri(request.uri.path()),
        canonical_query(request.uri.query().unwrap_or_default()),
        canonical_headers,
        authorization.signed_headers.join(";"),
        payload_hash,
    );
    let string_to_sign = format!(
        "{ALGORITHM}\n{timestamp}\n{}\n{}",
        authorization.scope,
        hex(&Sha256::digest(canonical_request.as_bytes())),
    );
    let signature = hex(&sign(
        &format!("AWS4{secret}"),
        &string_to_sign,
        authorization.scope,
    ));
    if !constant_time_eq(signature.as_bytes(), authorization.signature.as_bytes()) {
        return Err(invalid("the signature does not match"));
    }
    Ok(())
}

fn sign(initial: &str, string_to_sign: &str, scope: &str) -> Vec<u8> {
    let mut key = initial.as_bytes().to_vec();
    for part in scope.split('/').take(3) {
        key = hmac(&key, part.as_bytes());
    }
    key = hmac(&key, b"aws4_request");
    hmac(&key, string_to_sign.as_bytes())
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The lowercase hex SHA-256 of `bytes`, as `SigV4` spells a payload hash.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |acc, (l, r)| acc | (l ^ r))
            == 0
}

/// Percent-encodes every byte except the unreserved set, as AWS canonicalization requires.
fn uri_encode(value: &str, encode_slash: bool) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (byte == b'/' && !encode_slash);
        if unreserved {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    path.split('/')
        .map(|segment| uri_encode(segment, true))
        .collect::<Vec<_>>()
        .join("/")
}

fn canonical_query(query: &str) -> String {
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                uri_encode(&percent_decode(key), true),
                uri_encode(&percent_decode(value), true),
            )
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Decodes the percent escapes a client sent, so re-encoding is canonical.
///
/// `+` stays literal: the canonical form encodes it as `%2B`.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
