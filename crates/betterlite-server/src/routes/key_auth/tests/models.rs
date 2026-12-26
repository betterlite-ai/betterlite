use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::oauth_tokens::transport::{
    TokenInfoRequest, TokenInfoResponse, TokenInfoTransport, TokenInfoTransportError,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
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
use crate::routes::tests::state_for;
use crate::state::ServerState;

const JSON: &str = "application/json";
const FORM: &str = "Application/x-www-form-urlencoded; charset=UTF-8";
const MULTIPART: &str = "Multipart/Form-Data; boundary=test";

pub(crate) fn virtual_key_token(models: &[&str], routes: &[&str]) -> UserAPIKeyAuth {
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

pub(crate) fn install_key(state: &mut Arc<ServerState>, token: UserAPIKeyAuth) {
    let resolver: Arc<dyn MasterKeyResolver> = Arc::new(VirtualKeyResolver { token });
    let slot = Arc::get_mut(state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(resolver);
}

const UNPRICED: &str = "model_list:\n  - model_name: unpriced\n    model_info:\n      id: test-id\n    litellm_params:\n      model: openai/unpriced\n";

fn install_pricing(state: &ServerState) {
    let router = router_from_config(&state.config, false);
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(Some(router))),
    };
    *state.virtual_key_auth.central_ports.router.lock().unwrap() = Some(Arc::new(views));
}

#[rstest]
#[case::multipart_block("/v1/realtime?model=unpriced", MULTIPART, true)]
#[case::multipart_allow("/v1/realtime?model=unpriced", MULTIPART, false)]
#[case::block("/v1/realtime?model=unpriced", JSON, true)]
#[case::allow("/v1/realtime?model=unpriced", JSON, false)]
#[case::encoded_block("/v1/%72ealtime?model=unpriced", JSON, true)]
#[case::encoded_allow("/v1/%72ealtime?model=unpriced", JSON, false)]
#[tokio::test]
async fn websocket_multipart_pricing(#[case] path: &str, #[case] media: &str, #[case] block: bool) {
    let config = format!(
        "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  block_requests_for_models_without_pricing: {block}\n{UNPRICED}"
    );
    let mut state = state_from_yaml(&config);
    install_key(&mut state, virtual_key_token(&["unpriced"], &["/v1"]));
    install_pricing(&state);
    let response = upgrade_response(
        &state,
        path,
        &[("api-key", "sk-test"), ("content-type", media)],
    )
    .await;
    if block || media == MULTIPART {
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
    let form = [("api-key", "sk-test"), ("content-type", FORM)];
    let blue = upgrade_response(&state, "/v1/%72ealtime?model=blue", &form).await;
    assert_empty_forbidden(blue).await;
    let red = upgrade_response(&state, "/v1/%72ealtime?model=red", &form).await;
    assert_empty_forbidden(red).await;
    let headers = [("api-key", "sk-test"), ("content-type", JSON)];
    let denied = upgrade_response(&state, "/v1/%72ealtime?model=red", &headers).await;
    assert_empty_forbidden(denied).await;
    let allowed = upgrade_response(&state, "/v1/%72ealtime?model=blue", &headers).await;
    assert_virtual_key_reached(allowed).await;
}

#[rstest]
#[case::json_target("application/json", "group-one", true)]
#[case::json_source("application/json", "alias-one", false)]
#[case::form_target(FORM, "group-one", false)]
#[case::form_source(FORM, "alias-one", false)]
#[case::multipart_target(MULTIPART, "group-one", false)]
#[case::multipart_source(MULTIPART, "alias-one", false)]
#[tokio::test]
async fn websocket_alias_needs_json(
    #[case] media: &str,
    #[case] grant: &str,
    #[case] allowed: bool,
) {
    let state = state_with_virtual_key(&[grant]);
    let mut request = upgrade_request(
        "/v1/realtime?model=alias-one",
        &[("api-key", "sk-test"), ("content-type", media)],
    );
    request
        .extensions_mut()
        .insert(Arc::new(alias_rule("group-one")));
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
    let path = "/v1/realtime?model=blue%26model_list%3Done";
    let key = ("api-key", "sk-test");
    let denied = upgrade_response(&state, path, &[key, ("content-type", FORM)]).await;
    assert_empty_forbidden(denied).await;
    let response = upgrade_response(&state, path, &[key, ("content-type", JSON)]).await;
    assert_virtual_key_reached(response).await;
}

pub(super) fn alias_rule(target: &str) -> RewriteRule {
    let aliases = JsonObject::from([("alias-one".to_owned(), Json::Text(target.to_owned()))]);
    let settings = JsonObject::from([("model_group_alias".to_owned(), Json::Object(aliases))]);
    RewriteRule {
        key_aliases: None,
        team_aliases: None,
        key_settings: Some(Json::Object(settings)),
        team_id: None,
        teams: None,
        endpoint_marker: None,
        path_params: BTreeSet::new(),
    }
}

#[tokio::test]
async fn websocket_rejects_query_field() {
    let state = state_with_virtual_key(&["blue&model_list=one"]);
    let denied = upgrade_response(
        &state,
        "/v1/realtime?model=blue%26model_list%3Done&model_list=two",
        &[("api-key", "sk-test"), ("content-type", JSON)],
    )
    .await;
    assert_empty_forbidden(denied).await;
}

struct TokenInfo;

#[async_trait]
impl TokenInfoTransport for TokenInfo {
    async fn send(
        &self,
        _request: TokenInfoRequest,
    ) -> Result<TokenInfoResponse, TokenInfoTransportError> {
        Ok(TokenInfoResponse {
            status: 200,
            body: br#"{"active":true,"sub":"user-1"}"#.to_vec(),
        })
    }
}

fn oauth_state() -> Arc<ServerState> {
    let lookup = BTreeMap::from([(
        "OAUTH_TOKEN_INFO_ENDPOINT".to_owned(),
        "https://id.example/tokeninfo".to_owned(),
    )]);
    let config = ConfigLoader {lookup}.load(&format!(
        "general_settings:\n  master_key: sk-master\n  enable_oauth2_auth: true\n  litellm_key_header_name: x-custom-key\nlitellm_settings:\n  block_requests_for_models_without_pricing: true\n{UNPRICED}"
    )).unwrap();
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().oauth_tokens.transport = Arc::new(TokenInfo);
    install_pricing(&state);
    state
}

#[rstest]
#[case::multipart_unpriced(MULTIPART, "unpriced", false)]
#[case::multipart_unknown(MULTIPART, "unknown", false)]
#[case::json_unknown(JSON, "unknown", true)]
#[case::json_unpriced(JSON, "unpriced", false)]
#[case::json_alias("application/json", "alias-one", false)]
#[case::form_alias(FORM, "alias-one", false)]
#[case::multipart_alias(MULTIPART, "alias-one", false)]
#[tokio::test]
async fn websocket_oauth_pricing(#[case] media: &str, #[case] model: &str, #[case] allowed: bool) {
    let state = oauth_state();
    let mut request = upgrade_request(
        &format!("/v1/realtime?model={model}"),
        &[
            ("api-key", "opaque"),
            ("x-custom-key", "Bearer opaque"),
            ("content-type", media),
        ],
    );
    request
        .extensions_mut()
        .insert(Arc::new(alias_rule("unpriced")));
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
async fn websocket_oauth_admin_route_decodes_space() {
    let state = oauth_state();
    let headers = [("api-key", "opaque"), ("x-custom-key", "Bearer opaque")];
    let path = "/openai/live%20chat?model=unknown";
    let allowed = upgrade_response(&state, path, &headers).await;
    assert_virtual_key_reached(allowed).await;
    let mut restricted = oauth_state();
    Arc::get_mut(&mut restricted)
        .unwrap()
        .auth_route_policy
        .admin_only_routes
        .push("/openai/live chat".to_owned());
    let denied = upgrade_response(&restricted, path, &headers).await;
    assert_empty_forbidden(denied).await;
}
