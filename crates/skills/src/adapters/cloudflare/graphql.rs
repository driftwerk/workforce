use serde_json::{json, Map, Value};

use super::client::{account_tag, said, CloudflareError};

pub const MAX_QUERY_BYTES: usize = 32 * 1024;
const TAGS: [&str; 2] = ["zoneTag", "accountTag"];
const NO_ZONE: &str = "No zone matched: check the zoneTag with cloudflare.zones_list, and that the token has Zone › Analytics › Read on it";
const NO_ACCOUNT: &str = "No account matched: check the accountTag with cloudflare.accounts_list, and that the token has Account › Account Analytics › Read on it";

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Rows { data: Value, errors: Vec<Value> },
    Nothing(&'static str),
}

pub fn checked(query: &str) -> Result<&str, CloudflareError> {
    let query = query.trim();
    match query.len() {
        0 => Err(CloudflareError::Invalid(
            "query is empty: pass a GraphQL query".into(),
        )),
        n if n > MAX_QUERY_BYTES => Err(CloudflareError::Invalid(format!(
            "query is {n} bytes, over the {MAX_QUERY_BYTES} a query may be"
        ))),
        _ => Ok(query),
    }
}

pub fn variables(
    query: &str,
    given: Option<&Value>,
    account_id: Option<&str>,
) -> Result<Value, CloudflareError> {
    let given = match given {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(given)) => given.clone(),
        Some(_) => {
            return Err(CloudflareError::Invalid(
                "variables must be a JSON object".into(),
            ))
        }
    };
    let filled = account_id
        .filter(|_| declares(query, "accountTag") && !given.contains_key("accountTag"))
        .map(|id| ("accountTag".to_string(), json!(id)));
    given
        .into_iter()
        .chain(filled)
        .map(|(key, value)| match TAGS.contains(&key.as_str()) {
            true => tag(&key, &value).map(|id| (key, Value::String(id))),
            false => Ok((key, value)),
        })
        .collect::<Result<Map<_, _>, _>>()
        .map(Value::Object)
}

pub fn answer(body: Value) -> Result<Answer, CloudflareError> {
    let (data, errors) = match body {
        Value::Object(mut body) => (
            body.remove("data").unwrap_or(Value::Null),
            match body.remove("errors") {
                Some(Value::Array(errors)) => errors,
                _ => Vec::new(),
            },
        ),
        _ => (Value::Null, Vec::new()),
    };
    match (errors.is_empty(), holds_values(&data)) {
        (false, false) => Err(CloudflareError::Failed(
            said(&errors)
                .unwrap_or_else(|| "Cloudflare answered with errors and no data".to_string()),
        )),
        (false, true) => Ok(Answer::Rows { data, errors }),
        (true, _) => Ok(match nothing(&data) {
            Some(message) => Answer::Nothing(message),
            None => Answer::Rows {
                data,
                errors: Vec::new(),
            },
        }),
    }
}

fn declares(query: &str, variable: &str) -> bool {
    let wanted = format!("${variable}");
    query.match_indices(&wanted).any(|(at, _)| {
        !query[at + wanted.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
    })
}

fn tag(key: &str, value: &Value) -> Result<String, CloudflareError> {
    value
        .as_str()
        .and_then(|id| account_tag(id).ok())
        .ok_or_else(|| {
            CloudflareError::Invalid(format!(
                "{key} must be a 32-character Cloudflare id: resolve a zone name with cloudflare.zones_list, an account with cloudflare.accounts_list"
            ))
        })
}

fn holds_values(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Array(items) => items.iter().any(holds_values),
        Value::Object(fields) => fields.values().any(holds_values),
        _ => true,
    }
}

fn nothing(data: &Value) -> Option<&'static str> {
    [("zones", NO_ZONE), ("accounts", NO_ACCOUNT)]
        .into_iter()
        .find(|(scope, _)| data["viewer"][scope].as_array().is_some_and(Vec::is_empty))
        .map(|(_, message)| message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_oversized_queries_are_refused_and_others_pass_trimmed() {
        assert!(matches!(checked("  \n "), Err(CloudflareError::Invalid(_))));
        let huge = format!("{{ viewer {{ {} }} }}", "x".repeat(MAX_QUERY_BYTES));
        assert!(matches!(checked(&huge), Err(CloudflareError::Invalid(_))));
        assert_eq!(
            checked("  { viewer { zones { zoneTag } } }\n").unwrap(),
            "{ viewer { zones { zoneTag } } }"
        );
    }

    #[test]
    fn variables_must_be_an_object_and_tags_must_be_ids() {
        let query = "query($zoneTag: string) { viewer { zones { zoneTag } } }";
        assert_eq!(
            variables(query, Some(&json!([1])), None),
            Err(CloudflareError::Invalid(
                "variables must be a JSON object".into()
            ))
        );
        let short = json!({ "zoneTag": "a".repeat(31) });
        let refused = variables(query, Some(&short), None).unwrap_err();
        assert!(
            refused.to_string().starts_with("zoneTag must be"),
            "{refused}"
        );
        assert!(variables(query, Some(&json!({ "zoneTag": 7 })), None).is_err());
        let good = format!("{} ", "AB".repeat(16));
        assert_eq!(
            variables(
                query,
                Some(&json!({ "zoneTag": good, "since": "2026-12-01" })),
                None
            )
            .unwrap(),
            json!({ "zoneTag": "ab".repeat(16), "since": "2026-12-01" })
        );
        assert_eq!(variables(query, None, None).unwrap(), json!({}));
    }

    #[test]
    fn account_tag_is_filled_from_the_connection_only_when_used_and_absent() {
        let id = "0123456789abcdef0123456789abcdef";
        let other = "fedcba9876543210fedcba9876543210";
        let zone_only = "query($zoneTag: string) { viewer { zones { zoneTag } } }";
        let lookalike = "query($accountTagged: string) { viewer { accounts { accountTag } } }";
        let account = "query($accountTag: string) { viewer { accounts(filter: {accountTag: $accountTag}) { x } } }";
        assert_eq!(variables(zone_only, None, Some(id)).unwrap(), json!({}));
        assert_eq!(variables(lookalike, None, Some(id)).unwrap(), json!({}));
        let given = json!({ "accountTag": other });
        assert_eq!(
            variables(account, Some(&given), Some(id)).unwrap(),
            json!({ "accountTag": other })
        );
        assert_eq!(given, json!({ "accountTag": other }));
        assert_eq!(
            variables(account, None, Some(id)).unwrap(),
            json!({ "accountTag": id })
        );
        assert_eq!(variables(account, None, None).unwrap(), json!({}));
    }

    #[test]
    fn answer_maps_data_and_errors() {
        let refused = answer(json!({
            "data": null,
            "errors": [{
                "message": "zone does not have access to the path",
                "path": ["viewer", "zones", 0, "firewallEventsAdaptive"],
                "extensions": { "code": "authz" }
            }]
        }))
        .unwrap_err();
        let CloudflareError::Failed(text) = refused else {
            panic!("{refused:?}")
        };
        assert!(text.contains("does not have access to the path"), "{text}");
        assert!(
            text.contains("(at viewer.zones.0.firewallEventsAdaptive)"),
            "{text}"
        );
        assert!(text.contains("[authz]"), "{text}");

        let error = json!({ "message": "time range too large" });
        assert!(matches!(
            answer(
                json!({ "data": { "viewer": { "zones": [{ "x": null, "y": [], "z": {} }] } }, "errors": [error] })
            ),
            Err(CloudflareError::Failed(_))
        ));

        let partial = json!({ "viewer": { "zones": [{ "x": [{ "count": 3 }], "y": null }] } });
        assert_eq!(
            answer(json!({ "data": partial, "errors": [error] })).unwrap(),
            Answer::Rows {
                data: partial,
                errors: vec![error]
            }
        );

        assert_eq!(
            answer(json!({ "data": { "viewer": { "zones": [] } } })).unwrap(),
            Answer::Nothing(NO_ZONE)
        );
        assert!(NO_ZONE.contains("zones_list"));
        assert_eq!(
            answer(json!({ "data": { "viewer": { "accounts": [] } }, "errors": null })).unwrap(),
            Answer::Nothing(NO_ACCOUNT)
        );
        assert!(NO_ACCOUNT.contains("accounts_list"));

        let clean = json!({ "viewer": { "zones": [{ "x": [{ "count": 0 }] }] } });
        assert_eq!(
            answer(json!({ "data": clean, "errors": [] })).unwrap(),
            Answer::Rows {
                data: clean,
                errors: vec![]
            }
        );
    }
}
