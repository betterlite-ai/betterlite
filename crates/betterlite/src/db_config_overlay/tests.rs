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

use betterlite_config::sections::settings::JsonValue;

use crate::config_boot::test_support::{capture_logs, config_from_yaml, secret_lookup};
use crate::db_config_overlay::environ::{Resolver, collect_references};
use support::{environment, json, json_value};

const WALK_CONFIG: &str = "direct_string_in_list: [os.environ/UNTOUCHED, plain]\nlist:\n  - key: os.environ/IN_LIST\n  - direct: plain\n    flag: os.environ/FLAG\n  - os.environ/DIRECT_IN_LIST\nmissing: os.environ/MISSING\nnested:\n  inner: os.environ/INNER\n  plain: value\ntop: os.environ/TOP\n";

fn nested_json(levels: usize, leaf: &str) -> String {
    format!("{}{leaf}{}", "{\"a\":".repeat(levels), "}".repeat(levels))
}

fn nested_source(levels: usize) -> String {
    format!(
        "{{\"outer\": {}}}\n",
        nested_json(levels, "\"os.environ/DEEP\"")
    )
}

#[test]
fn environ_walk_resolver_and_collector_visit_the_same_references() {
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

#[test]
fn environ_walk_resolves_at_the_depth_limit() {
    let (logs, _guard) = capture_logs();
    let mut collected = config_from_yaml(&nested_source(100));
    assert_eq!(collect_references(&mut collected), vec!["DEEP".to_owned()]);
    let mut resolved = config_from_yaml(&nested_source(100));
    let lookup = secret_lookup(None);
    let env = environment(&[("DEEP", "deep")]);
    Resolver {
        lookup: &lookup,
        env: &env,
    }
    .resolve_entries(resolved.values_mut(), 0)
    .unwrap();
    assert_eq!(resolved["outer"], json_value(&nested_json(100, "\"deep\"")));
    assert!(
        !logs
            .contents()
            .contains("Maximum recursion depth (100) reached while processing config.")
    );
}

#[test]
fn environ_walk_stops_past_the_depth_limit() {
    let (logs, _guard) = capture_logs();
    let mut collected = config_from_yaml(&nested_source(101));
    assert!(collect_references(&mut collected).is_empty());
    let mut resolved = config_from_yaml(&nested_source(101));
    let lookup = secret_lookup(None);
    let env = environment(&[("DEEP", "deep")]);
    Resolver {
        lookup: &lookup,
        env: &env,
    }
    .resolve_entries(resolved.values_mut(), 0)
    .unwrap();
    assert_eq!(
        resolved["outer"],
        json_value(&nested_json(101, "\"os.environ/DEEP\""))
    );
    assert!(
        logs.contents()
            .contains("Maximum recursion depth (100) reached while processing config.")
    );
}
