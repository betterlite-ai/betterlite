#![cfg(test)]

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use super::params_with_reasoning_override;

fn info(entries: &[(&str, Json)]) -> IndexMap<String, Json> {
    let mut map = IndexMap::new();
    for (key, value) in entries {
        map.insert((*key).to_owned(), value.clone());
    }
    map
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn object(entries: &[(&str, Json)]) -> Json {
    Json::Object(info(entries))
}

fn number(value: u64) -> Json {
    Json::Number(Number::from(value))
}

#[test]
fn a_request_effort_drops_every_native_carrier() {
    let deployment_params = info(&[
        ("thinking", object(&[("type", text("enabled"))])),
        (
            "output_config",
            object(&[("effort", text("low")), ("other", Json::Bool(true))]),
        ),
        ("reasoning", object(&[("effort", text("low"))])),
        (
            "extra_body",
            object(&[
                ("reasoning_effort", text("low")),
                ("thinking", object(&[("type", text("enabled"))])),
                ("temperature", number(1)),
                ("output_config", object(&[("effort", text("low"))])),
            ]),
        ),
    ]);
    let request = info(&[("reasoning_effort", text("high"))]);
    assert_eq!(
        params_with_reasoning_override(&deployment_params, &request),
        info(&[
            ("output_config", object(&[("other", Json::Bool(true))])),
            ("extra_body", object(&[("temperature", number(1))])),
        ])
    );
}

#[test]
fn without_a_request_effort_every_carrier_stays() {
    let deployment_params = info(&[
        ("thinking", object(&[("type", text("enabled"))])),
        ("extra_body", object(&[("reasoning_effort", text("low"))])),
    ]);
    assert_eq!(
        params_with_reasoning_override(&deployment_params, &IndexMap::new()),
        deployment_params
    );
    assert_eq!(
        params_with_reasoning_override(
            &deployment_params,
            &info(&[("reasoning_effort", Json::Null)])
        ),
        deployment_params
    );
}

#[test]
fn an_extra_body_that_empties_is_removed() {
    let deployment_params = info(&[("extra_body", object(&[("reasoning_effort", text("low"))]))]);
    let request = info(&[("reasoning_effort", text("high"))]);
    assert_eq!(
        params_with_reasoning_override(&deployment_params, &request),
        IndexMap::new()
    );
}

#[test]
fn a_non_object_extra_body_is_left_alone() {
    let deployment_params = info(&[("extra_body", text("keep"))]);
    let request = info(&[("reasoning_effort", text("high"))]);
    assert_eq!(
        params_with_reasoning_override(&deployment_params, &request),
        deployment_params
    );
}
