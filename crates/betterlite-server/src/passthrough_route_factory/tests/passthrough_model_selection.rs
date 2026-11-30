use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::support;

async fn selected_model(
    settings: &str,
    user_model: Option<&str>,
    alias_map: &[(&str, &str)],
    auth: &UserAPIKeyAuth,
    body: &str,
) -> String {
    let scripted = support::scripted();
    let mut service = support::service(&scripted);
    service.general_settings = support::json_map(settings);
    service.user_model = user_model.map(str::to_owned);
    service.model_alias_map = alias_map
        .iter()
        .map(|(from, to)| ((*from).to_owned(), (*to).to_owned()))
        .collect();
    let (endpoint, _adapter_id) = support::adapter_endpoint_with(
        &scripted,
        service,
        support::params(support::ADAPTER_TARGET),
    );
    scripted.state().router = Some(support::router());
    let mut request = support::request(body);
    support::call(&endpoint, &mut request, auth, None)
        .await
        .unwrap();
    support::first_adapter_data(&scripted)["model"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn the_user_model_wins_over_the_completion_model() {
    let auth = support::default_auth();
    let model = selected_model(
        r#"{"completion_model": "completion-default"}"#,
        Some("cli-model"),
        &[],
        &auth,
        r#"{"model": "request-model"}"#,
    )
    .await;
    assert_eq!(model, "cli-model");
}

#[tokio::test]
async fn the_completion_model_is_used_without_a_user_model() {
    let auth = support::default_auth();
    let model = selected_model(
        r#"{"completion_model": "completion-default"}"#,
        None,
        &[],
        &auth,
        r#"{"model": "request-model"}"#,
    )
    .await;
    assert_eq!(model, "completion-default");
}

#[tokio::test]
async fn the_request_model_is_the_last_choice() {
    let auth = support::default_auth();
    let model = selected_model("{}", None, &[], &auth, r#"{"model": "request-model"}"#).await;
    assert_eq!(model, "request-model");
}

#[tokio::test]
async fn the_global_alias_map_applies_first() {
    let auth = support::default_auth();
    let model = selected_model(
        "{}",
        None,
        &[("request-model", "global-model")],
        &auth,
        r#"{"model": "request-model"}"#,
    )
    .await;
    assert_eq!(model, "global-model");
}

#[tokio::test]
async fn the_per_key_aliases_apply_to_the_global_result() {
    let auth = support::key(
        r#"{"api_key": "sk-test", "user_id": "user-1", "aliases": {"global-model": "key-model"}}"#,
    );
    let model = selected_model(
        "{}",
        None,
        &[("request-model", "global-model")],
        &auth,
        r#"{"model": "request-model"}"#,
    )
    .await;
    assert_eq!(model, "key-model");
}

#[tokio::test]
async fn a_model_that_is_not_a_string_is_refused() {
    let scripted = support::scripted();
    let service = support::service(&scripted);
    let (endpoint, _adapter_id) = support::adapter_endpoint_with(
        &scripted,
        service,
        support::params(support::ADAPTER_TARGET),
    );
    let mut request = support::request(r#"{"model": 5}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "model must be a string");
    assert_eq!(error.code, "400");
}
