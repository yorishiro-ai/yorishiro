//! PostgreSQL `jsonb @>` semantics for JSON stored in SQLite.

use sea_orm::entity::prelude::BigDecimal;
use serde_json::Value;

pub(super) fn contains(data: &Value, filter: &Value) -> bool {
    // Only a top-level array can contain a scalar directly.
    if let Value::Array(elements) = data
        && !filter.is_array()
        && !filter.is_object()
    {
        return elements
            .iter()
            .any(|element| contains_at_level(element, filter));
    }
    contains_at_level(data, filter)
}

fn contains_at_level(data: &Value, filter: &Value) -> bool {
    match (data, filter) {
        (Value::Object(data), Value::Object(filter)) => filter.iter().all(|(key, wanted)| {
            data.get(key)
                .is_some_and(|found| contains_at_level(found, wanted))
        }),
        (Value::Array(data), Value::Array(filter)) => filter
            .iter()
            .all(|wanted| data.iter().any(|found| contains_at_level(found, wanted))),
        (Value::Number(data), Value::Number(filter)) if data != filter => {
            // Compare the stored decimal values without rounding integers to f64.
            matches!(
                (data.to_string().parse::<BigDecimal>(), filter.to_string().parse::<BigDecimal>()),
                (Ok(data), Ok(filter)) if data == filter
            )
        }
        (data, filter) => data == filter,
    }
}
