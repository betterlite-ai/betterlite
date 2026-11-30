use betterlite_config::sections::settings::JsonValue;

use super::super::ports::AdapterAnswer;
use super::super::testing::HeaderCallRecord;
use super::support;

#[tokio::test]
async fn the_hidden_params_reach_the_custom_headers_call() {
    let scripted = support::scripted();
    scripted.state().answer = AdapterAnswer {
        hidden_params: Some(support::json_map(
            r#"{"model_id": "model-1", "cache_key": "cache-1", "api_base": "http://up.example", "response_cost": 0.5}"#,
        )),
        body: JsonValue::Null,
    };
    let mut service = support::service(&scripted);
    service.version = Some("1.0.0".to_owned());
    let (endpoint, _adapter_id) = support::adapter_endpoint_with(
        &scripted,
        service,
        support::params(support::ADAPTER_TARGET),
    );
    scripted.state().router = Some(support::router());
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let expected = HeaderCallRecord {
        model_id: Some("model-1".to_owned()),
        cache_key: Some("cache-1".to_owned()),
        api_base: Some("http://up.example".to_owned()),
        version: Some("1.0.0".to_owned()),
        response_cost: Some(support::json("0.5")),
    };
    assert_eq!(support::first_header_call(&scripted), expected);
}

#[tokio::test]
async fn missing_hidden_params_are_passed_as_none() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_header_call(&scripted),
        HeaderCallRecord::default()
    );
}

#[tokio::test]
async fn empty_and_falsy_hidden_params_are_passed_as_none() {
    let scripted = support::scripted();
    scripted.state().answer = AdapterAnswer {
        hidden_params: Some(support::json_map(
            r#"{"model_id": "", "cache_key": null, "api_base": "", "response_cost": 0.0}"#,
        )),
        body: JsonValue::Null,
    };
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_header_call(&scripted),
        HeaderCallRecord::default()
    );
}

#[tokio::test]
async fn a_non_zero_response_cost_is_kept() {
    let scripted = support::scripted();
    scripted.state().answer = AdapterAnswer {
        hidden_params: Some(support::json_map(r#"{"response_cost": 1.25}"#)),
        body: JsonValue::Null,
    };
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_header_call(&scripted).response_cost,
        Some(support::json("1.25"))
    );
}

#[tokio::test]
async fn response_cost_follows_python_truthiness_across_json_types() {
    for (hidden, expected) in [
        (
            r#"{"response_cost": "0.5"}"#,
            Some(support::json("\"0.5\"")),
        ),
        (r#"{"response_cost": [1]}"#, Some(support::json("[1]"))),
        (
            r#"{"response_cost": {"a": 1}}"#,
            Some(support::json(r#"{"a": 1}"#)),
        ),
        (r#"{"response_cost": ""}"#, None),
        (r#"{"response_cost": []}"#, None),
        (r#"{"response_cost": {}}"#, None),
    ] {
        let scripted = support::scripted();
        scripted.state().answer = AdapterAnswer {
            hidden_params: Some(support::json_map(hidden)),
            body: JsonValue::Null,
        };
        let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
        let mut request = support::request(r#"{"model": "gpt-4"}"#);
        support::call_default(&endpoint, &mut request)
            .await
            .unwrap();
        assert_eq!(
            support::first_header_call(&scripted).response_cost,
            expected
        );
    }
}
