use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    VirtualKeyResolver, assert_empty_forbidden, assert_virtual_key_reached, keyed_router,
    state_from_yaml, state_with_master_key, upgrade_request, upgrade_response,
};
use crate::auth::auth_context_sources::rewrite::RewriteRule;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;
use crate::router_views::RouterViews;
use crate::state::ServerState;

const FORM: &str = "Application/x-www-form-urlencoded; charset=UTF-8";
const MULTIPART: &str = "Multipart/Form-Data; boundary=test";

fn virtual_key_token(models: &[&str], routes: &[&str]) -> UserAPIKeyAuth {
    let fields = BTreeMap::from([
        (
            "token".to_owned(),
            JsonData::String("sk-test-hash".to_owned()),
        ),
        ("user_id".to_owned(), JsonData::String("user-1".to_owned())),
        (
            "allowed_routes".to_owned(),
            JsonData::Array(
                routes
                    .iter()
                    .map(|route| JsonData::String((*route).to_owned()))
                    .collect(),
            ),
        ),
        (
            "models".to_owned(),
            JsonData::Array(
                models
                    .iter()
                    .map(|model| JsonData::String((*model).to_owned()))
                    .collect(),
            ),
        ),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn state_with_virtual_key(models: &[&str]) -> Arc<ServerState> {
    let mut state = state_with_master_key();
    install_key(&mut state, virtual_key_token(models, &[]));
    state
}

fn install_key(state: &mut Arc<ServerState>, token: UserAPIKeyAuth) {
    let resolver: Arc<dyn MasterKeyResolver> = Arc::new(VirtualKeyResolver { token });
    let slot = Arc::get_mut(state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(resolver);
}

#[rstest]
#[case::block(true)]
#[case::allow(false)]
#[tokio::test]
async fn websocket_multipart_pricing(#[case] block: bool) {
    let config = format!(
        "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  block_requests_for_models_without_pricing: {block}\nmodel_list:\n  - model_name: unpriced\n    model_info:\n      id: test-id\n    litellm_params:\n      model: openai/unpriced\n"
    );
    let mut state = state_from_yaml(&config);
    install_key(&mut state, virtual_key_token(&["unpriced"], &[]));
    let router = router_from_config(&state.config, false);
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(Some(router))),
    };
    *state.virtual_key_auth.central_ports.router.lock().unwrap() = Some(Arc::new(views));
    let response = upgrade_response(
        &state,
        "/v1/realtime?model=unpriced",
        &[("api-key", "sk-test"), ("content-type", MULTIPART)],
    )
    .await;
    if block {
        assert_empty_forbidden(response).await;
    } else {
        assert_virtual_key_reached(response).await;
    }
}

#[tokio::test]
async fn websocket_encoded_path_grants() {
    let token = virtual_key_token(&["blue"], &["/v1"]);
    let mut state = state_with_master_key();
    install_key(&mut state, token);
    let headers = [("api-key", "sk-test"), ("content-type", FORM)];
    let denied = upgrade_response(&state, "/v1/%72ealtime?model=red", &headers).await;
    assert_empty_forbidden(denied).await;
    let allowed = upgrade_response(&state, "/v1/%72ealtime?model=blue", &headers).await;
    assert_virtual_key_reached(allowed).await;
}

#[rstest]
#[case::json_target("application/json", "group-one", true)]
#[case::json_source("application/json", "alias-one", false)]
#[case::form_target(FORM, "group-one", false)]
#[case::form_source(FORM, "alias-one", true)]
#[case::multipart_target(MULTIPART, "group-one", false)]
#[case::multipart_source(MULTIPART, "alias-one", true)]
#[tokio::test]
async fn websocket_alias_needs_json(
    #[case] media: &str,
    #[case] grant: &str,
    #[case] allowed: bool,
) {
    let state = state_with_virtual_key(&[grant]);
    let rule = RewriteRule {
        key_aliases: None,
        team_aliases: None,
        key_settings: Some(
            serde_json::from_str(r#"{"model_group_alias":{"alias-one":"group-one"}}"#).unwrap(),
        ),
        team_id: None,
        teams: None,
        endpoint_marker: None,
        path_params: BTreeSet::new(),
    };
    let mut request = upgrade_request(
        "/v1/realtime?model=alias-one",
        &[("api-key", "sk-test"), ("content-type", media)],
    );
    request.extensions_mut().insert(Arc::new(rule));
    let response = keyed_router(&state, "/v1/realtime")
        .oneshot(request)
        .await
        .unwrap();
    if allowed {
        assert_virtual_key_reached(response).await;
    } else {
        assert_empty_forbidden(response).await;
    }
}

#[tokio::test]
async fn websocket_model_delimiters() {
    let state = state_with_virtual_key(&["blue&model_list=one"]);
    let response = upgrade_response(
        &state,
        "/v1/realtime?model=blue%26model_list%3Done",
        &[("api-key", "sk-test"), ("content-type", FORM)],
    )
    .await;
    assert_virtual_key_reached(response).await;
}
