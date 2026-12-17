#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use super::{deployments, parse, resolve, scope};
use crate::api::request_intake::IntakeCaller;
use crate::routes::tests::state_for;
use axum::extract::FromRequestParts as _;
use axum::http::Request;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_inference::router_weights::Invalid;
use betterlite_server_management::router_weight_references::reference::{
    RouterWeightDeployment, validate_weight_reference,
};
use betterlite_server_management::router_weight_references::settings::validate_settings_weights;
use futures_util::future::abortable;
use rstest::rstest;

const CONFIG: &str = "model_list:
- model_name: g
  litellm_params: {model: openai/gpt-4, weight: 1}
  model_info: {id: a}
- model_name: g
  litellm_params: {model: openai/gpt-4o}
  model_info: {id: b}
router_settings: {model_group_alias: {alias: g}, weights: {g: {b: 1}}}";

#[rstest]
#[case::configured("{}", "b")]
#[case::clear(r#"{"weights":{}}"#, "a")]
#[case::empty_group(r#"{"weights":{"g":{}}}"#, "a")]
#[case::none_eligible(r#"{"weights":{"g":{"a":0,"missing":1}}}"#, "a")]
#[case::invalid_saved(r#"{"weights":{"g":{"a":0}}}"#, "a")]
#[case::wrong_group(r#"{"weights":{"h":{"b":1}}}"#, "a")]
#[case::precedence(r#"{"weights":{"g":{"a":0,"b":0.25}}}"#, "b")]
#[tokio::test]
async fn router_weights_behaviors(#[case] saved: &str, #[case] expected: &str) {
    let lookup = BTreeMap::new();
    let state = state_for(&ConfigLoader { lookup }.load(CONFIG).unwrap());
    let mut auth = master_caller();
    let fields = serde_json::from_str(&format!(r#"{{"router_settings":{saved}}}"#)).unwrap();
    auth.principal.source_key.0 = Some(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap());
    let mut parts = Request::new(()).into_parts().0;
    parts.extensions.insert(auth);
    parts.extensions.insert(Arc::clone(&state));
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let choice = scope(&caller, Some("alias")).await;
    assert_eq!(choice.pick(&state.executor).unwrap().model_id, expected);
}

#[tokio::test]
async fn router_weights_boundaries() {
    let mut body = br#"{"weights":{"public":{"dep":1}}}"#.to_vec();
    body.resize(1_048_576, b' ');
    assert!(parse(&body).unwrap().unwrap()["public"].contains_key("dep"));
    body.push(b' ');
    assert!(matches!(parse(&body), Err(Invalid::TooLarge)));
    assert!(matches!(parse(b"!"), Err(Invalid::Json(_))));
    let boolean = parse(br#"{"weights":{"g":{"a":false}}}"#);
    assert!(matches!(boolean, Err(Invalid::Settings(_))));
    let yaml = "model_list:
- model_name: private
  litellm_params: {model: openai/gpt-4}
  model_info: {id: dep, team_id: red, team_public_model_name: public}";
    let lookup = BTreeMap::new();
    let state = state_for(&ConfigLoader { lookup }.load(yaml).unwrap());
    let other = resolve("public", Some(&state.config), None, Some("blue"));
    assert_eq!(other.model, "public");
    let choice = resolve("public", Some(&state.config), None, Some("red"));
    assert_eq!(choice.pick(&state.executor).unwrap().model_id, "dep");
    let set = deployments(&state).unwrap();
    let row = &set.catalog.models[set.catalog.id_index["dep"]];
    let deployment = RouterWeightDeployment {
        model_name: row.model_name.clone(),
        model_info: serde_json::to_value(&row.model_info)
            .and_then(serde_json::from_value)
            .unwrap(),
    };
    validate_weight_reference("public", "dep", Some("red"), None, Some(&deployment)).unwrap();
    let error = validate_weight_reference("public", "dep", Some("blue"), None, Some(&deployment))
        .unwrap_err();
    assert_eq!(error.status_code().unwrap().as_u16(), 400);
    let settings: Json = serde_json::from_slice(&body).unwrap();
    let validate =
        || validate_settings_weights(Some(&settings), Some("red"), None, Some(&set.catalog));
    let (pending, stop) = abortable(validate());
    stop.abort();
    assert!(pending.await.is_err());
    let failure = validate().await.unwrap_err();
    assert_eq!(failure.status_code().unwrap().as_u16(), 503);
}

#[rstest]
fn replays_the_weights_corpus(#[files("fuzz/corpus/weights/*")] path: PathBuf) {
    let _parsed = parse(&fs::read(path).unwrap());
}
