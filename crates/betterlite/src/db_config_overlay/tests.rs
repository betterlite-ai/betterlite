#![cfg(test)]

mod environ;
mod general;
mod live_config;
mod pass_through;
mod port;
mod reload;
mod rows;
mod scrub;
mod support;
mod tracebacks;

use std::iter::once;

use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;

use crate::config_boot::test_support::{capture_logs, config_from_yaml, secret_lookup};
use crate::db_config_overlay::environ::{Resolver, collect_references};
use support::{environment, json};

const WALK_CONFIG: &str = "direct_string_in_list: [os.environ/UNTOUCHED, plain]\nlist:\n  - key: os.environ/IN_LIST\n  - direct: plain\n    flag: os.environ/FLAG\n  - os.environ/DIRECT_IN_LIST\nmissing: os.environ/MISSING\nnested:\n  inner: os.environ/INNER\n  plain: value\ntop: os.environ/TOP\n";

fn nested_value(levels: usize, leaf: &str) -> JsonValue {
    let mut value = JsonValue::String(leaf.to_owned());
    for _ in 0..levels {
        value = JsonValue::Object(once(("a".to_owned(), value)).collect());
    }
    value
}

fn nested_config(levels: usize, leaf: &str) -> ConfigMap {
    ConfigMap::from([("outer".to_owned(), nested_value(levels, leaf))])
}

#[tokio::test]
async fn environ_walk_resolver_and_collector_visit_the_same_references() {
    let mut collected = config_from_yaml(WALK_CONFIG);
    let names = collect_references(&mut collected);
    assert_eq!(
        names,
        vec![
            "IN_LIST".to_owned(),
            "FLAG".to_owned(),
            "MISSING".to_owned(),
            "INNER".to_owned(),
            "TOP".to_owned(),
        ]
    );
    let mut resolved = config_from_yaml(WALK_CONFIG);
    let lookup = secret_lookup(None);
    let env = environment(&[
        ("IN_LIST", "list-secret"),
        ("FLAG", "True"),
        ("INNER", "inner-secret"),
        ("TOP", "top-secret"),
    ]);
    Resolver {
        lookup: &lookup,
        env: &env,
    }
    .resolve_entries(resolved.values_mut(), 0)
    .await
    .unwrap();
    let value: JsonValue = resolved.into_iter().collect();
    let expected = json!({
        "direct_string_in_list": ["os.environ/UNTOUCHED", "plain"],
        "list": [{"key": "list-secret"}, {"direct": "plain", "flag": true}, "os.environ/DIRECT_IN_LIST"],
        "missing": null,
        "nested": {"inner": "inner-secret", "plain": "value"},
        "top": "top-secret"
    });
    assert_eq!(value, expected);
}

#[tokio::test]
async fn environ_walk_resolves_at_the_depth_limit() {
    let (logs, _guard) = capture_logs();
    let mut collected = nested_config(100, "os.environ/DEEP");
    assert_eq!(collect_references(&mut collected), vec!["DEEP".to_owned()]);
    let mut resolved = nested_config(100, "os.environ/DEEP");
    let lookup = secret_lookup(None);
    let env = environment(&[("DEEP", "deep")]);
    Resolver {
        lookup: &lookup,
        env: &env,
    }
    .resolve_entries(resolved.values_mut(), 0)
    .await
    .unwrap();
    assert_eq!(resolved["outer"], nested_value(100, "deep"));
    assert!(
        !logs
            .contents()
            .contains("Maximum recursion depth (100) reached while processing config.")
    );
}

#[tokio::test]
async fn environ_walk_stops_past_the_depth_limit() {
    let (logs, _guard) = capture_logs();
    let mut collected = nested_config(101, "os.environ/DEEP");
    assert!(collect_references(&mut collected).is_empty());
    let mut resolved = nested_config(101, "os.environ/DEEP");
    let lookup = secret_lookup(None);
    let env = environment(&[("DEEP", "deep")]);
    Resolver {
        lookup: &lookup,
        env: &env,
    }
    .resolve_entries(resolved.values_mut(), 0)
    .await
    .unwrap();
    assert_eq!(resolved["outer"], nested_value(101, "os.environ/DEEP"));
    assert!(
        logs.contents()
            .contains("Maximum recursion depth (100) reached while processing config.")
    );
}
