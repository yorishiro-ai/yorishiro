//! Shared wall-clock and timezone policy for application, database, and queue boundaries.
//!
//! Domain durations and monotonic deadlines remain owned by their callers.
//! Database-generated timestamps keep the database clock and compare as instants.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Deserializer};

pub type Timezone = Tz;

#[must_use]
pub(crate) fn now() -> DateTime<Utc> {
    Utc::now()
}

#[must_use]
pub(crate) fn database_instant(instant: DateTime<Utc>) -> DateTime<chrono::FixedOffset> {
    instant.into()
}

pub fn parse_timezone(name: &str) -> Result<Tz, chrono_tz::ParseError> {
    name.parse()
}

pub(super) fn deserialize_timezone<'de, D: Deserializer<'de>>(input: D) -> Result<Tz, D::Error> {
    let name = String::deserialize(input)?;
    parse_timezone(&name).map_err(|_| {
        serde::de::Error::custom(format!(
            "settings.timezone must be a valid IANA timezone, got {name:?}"
        ))
    })
}

pub fn in_timezone<T: chrono::TimeZone>(instant: &DateTime<T>, timezone: Tz) -> DateTime<Tz> {
    instant.with_timezone(&timezone)
}

#[must_use]
pub(crate) fn render<T: chrono::TimeZone>(
    ctx: &loco_rs::app::AppContext,
    instant: &DateTime<T>,
) -> DateTime<Tz> {
    // A deployment always installs the configured zone at boot; rendering in UTC is
    // preferable to panicking a request when one is missing (a test harness, for example).
    let zone = ctx
        .shared_store
        .get_ref::<Tz>()
        .map_or(chrono_tz::UTC, |zone| *zone);
    in_timezone(instant, zone)
}
