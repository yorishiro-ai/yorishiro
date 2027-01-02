//! An AWS-style trust policy for an IAM role: which OIDC issuer may assume it,
//! and under which `StringEquals` conditions.
//!
//! The document is stored data, so it is parsed with `serde` and validated
//! before a role accepts it. Only the supported policy shape is
//! accepted: a `Federated` principal, the
//! `sts:AssumeRoleWithWebIdentity` action and `StringEquals` conditions.

use serde::Deserialize;

use crate::error::YorishiroError;

const ASSUME_ROLE_WITH_WEB_IDENTITY: &str = "sts:AssumeRoleWithWebIdentity";
const MAX_ISSUER_LENGTH: usize = 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrustPolicy {
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "Statement")]
    statements: OneOrMany<Statement>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Statement {
    #[serde(rename = "Sid", default)]
    _sid: Option<String>,
    #[serde(rename = "Effect")]
    effect: Effect,
    #[serde(rename = "Principal")]
    principal: Principal,
    #[serde(rename = "Action")]
    action: OneOrMany<String>,
    #[serde(rename = "Condition", default)]
    condition: Condition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum Effect {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Principal {
    #[serde(rename = "Federated")]
    federated: OneOrMany<String>,
}

type Condition =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, OneOrMany<String>>>;

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    fn iter(&self) -> impl Iterator<Item = &T> {
        match self {
            Self::One(value) => std::slice::from_ref(value).iter(),
            Self::Many(values) => values.iter(),
        }
    }
}

impl TrustPolicy {
    pub(super) fn from_value(value: &serde_json::Value) -> Result<Self, YorishiroError> {
        serde_json::from_value(value.clone())
            .map_err(|_| invalid("assume_role_policy must be an IAM trust policy document"))
    }

    pub(super) fn validate(&self) -> Result<(), YorishiroError> {
        if self.version != "2012-10-17" {
            return Err(invalid("assume_role_policy must use Version 2012-10-17"));
        }
        if self.statements.iter().next().is_none() {
            return Err(invalid("assume_role_policy needs at least one statement"));
        }
        for statement in self.statements.iter() {
            if statement.effect == Effect::Deny {
                return Err(invalid("only Effect Allow is supported"));
            }
            if !statement
                .action
                .iter()
                .any(|action| action == ASSUME_ROLE_WITH_WEB_IDENTITY)
            {
                return Err(invalid(
                    "each statement must allow sts:AssumeRoleWithWebIdentity",
                ));
            }
            let issuers: Vec<&str> = statement
                .principal
                .federated
                .iter()
                .map(String::as_str)
                .collect();
            if issuers.is_empty() {
                return Err(invalid("a Federated principal is required"));
            }
            for issuer in &issuers {
                validate_issuer(issuer)?;
            }
            let mut has_audience = false;
            let mut has_subject = false;
            for (operator, entries) in &statement.condition {
                if operator != "StringEquals" {
                    return Err(invalid("only StringEquals conditions are supported"));
                }
                for (key, values) in entries {
                    let (host, claim) = key
                        .rsplit_once(':')
                        .ok_or_else(|| invalid("a condition key must be <host>:<claim>"))?;
                    if !issuers
                        .iter()
                        .any(|issuer| issuer_host(issuer) == host.to_lowercase())
                    {
                        return Err(invalid(
                            "a condition key must name the host of a Federated principal",
                        ));
                    }
                    match claim {
                        "aud" => has_audience = true,
                        "sub" => has_subject = true,
                        _ => {
                            return Err(invalid(
                                "only the :aud and :sub condition keys are supported",
                            ));
                        }
                    }
                    if values
                        .iter()
                        .any(|value| value.is_empty() || value.len() > 1024)
                    {
                        return Err(invalid("a condition value must be 1 to 1024 characters"));
                    }
                }
            }
            if !has_audience || !has_subject {
                return Err(invalid(
                    "each statement needs StringEquals conditions for :aud and :sub",
                ));
            }
        }
        Ok(())
    }
}

/// The host of an issuer URL, which prefixes its condition keys.
fn issuer_host(issuer: &str) -> String {
    issuer
        .split_once("://")
        .map_or(issuer, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

fn validate_issuer(issuer: &str) -> Result<(), YorishiroError> {
    let url = reqwest::Url::parse(issuer).map_err(|_| invalid("an issuer must be an HTTPS URL"))?;
    if url.scheme() != "https"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || issuer.len() > MAX_ISSUER_LENGTH
    {
        return Err(invalid("an issuer must be an HTTPS URL"));
    }
    Ok(())
}

fn invalid(message: &str) -> YorishiroError {
    YorishiroError::invalid_input(
        message,
        "provide an OIDC trust policy with a Federated principal and StringEquals conditions",
    )
}
