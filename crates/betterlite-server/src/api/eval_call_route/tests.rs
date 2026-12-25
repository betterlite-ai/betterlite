#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use crate::pre_call::route_type::RouteType;
use crate::route_read_through::ModelNotFoundCause as _;

use super::{EvalCallKind, EvalCallRoute, EvalDeployments, EvalRouteError};

#[derive(Default)]
struct FakeDeployments {
    by_id: Option<JsonMap>,
    by_group: Option<JsonMap>,
    id_calls: Mutex<Vec<String>>,
    group_calls: Mutex<Vec<String>>,
}

impl FakeDeployments {
    fn new(by_id: Option<JsonMap>, by_group: Option<JsonMap>) -> Self {
        Self {
            by_id,
            by_group,
            id_calls: Mutex::new(Vec::new()),
            group_calls: Mutex::new(Vec::new()),
        }
    }

    fn id_calls(&self) -> Vec<String> {
        self.id_calls.lock().unwrap().clone()
    }

    fn group_calls(&self) -> Vec<String> {
        self.group_calls.lock().unwrap().clone()
    }
}

impl EvalDeployments for FakeDeployments {
    fn credentials_for_id(&self, model_id: &str) -> Option<JsonMap> {
        self.id_calls.lock().unwrap().push(model_id.to_owned());
        self.by_id.clone()
    }

    fn group_params(&self, model_group: &str) -> Option<JsonMap> {
        self.group_calls
            .lock()
            .unwrap()
            .push(model_group.to_owned());
        self.by_group.clone()
    }
}

struct FakeBlocked {
    blocked: bool,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeBlocked {
    fn new(blocked: bool) -> Self {
        Self {
            blocked,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl BlockedModels for FakeBlocked {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push((model.to_owned(), team_id.map(str::to_owned)));
        self.blocked
    }
}

fn deployments_port(fake: &Arc<FakeDeployments>) -> Arc<dyn EvalDeployments> {
    Arc::<FakeDeployments>::clone(fake)
}

fn blocked_port(fake: &Arc<FakeBlocked>) -> Arc<dyn BlockedModels> {
    Arc::<FakeBlocked>::clone(fake)
}

fn text(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

fn map(entries: &[(&str, JsonValue)]) -> JsonMap {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn data_for(model: &str) -> JsonMap {
    map(&[("model", text(model))])
}

fn all_override_settings() -> JsonMap {
    map(&[
        ("fallbacks", JsonValue::Array(vec![text("fallback-group")])),
        (
            "context_window_fallbacks",
            JsonValue::Array(vec![text("context-group")]),
        ),
        (
            "content_policy_fallbacks",
            JsonValue::Array(vec![text("policy-group")]),
        ),
        ("num_retries", JsonValue::from(3_u64)),
        ("timeout", JsonValue::from(99_u64)),
        (
            "model_group_retry_policy",
            JsonValue::Object(map(&[("gpt-4o", JsonValue::from(2_u64))])),
        ),
        ("routing_strategy", text("simple-shuffle")),
        ("enable_tag_filtering", JsonValue::from(true)),
        ("unrelated", text("left-behind")),
    ])
}

#[rstest]
#[case::api_key("api_key")]
#[case::api_base("api_base")]
fn api_key_or_base_without_router_returns_data_unchanged(#[case] key: &str) {
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), None);
    let mut data = map(&[
        ("model", text("gpt-4o")),
        ("user_config", text("ignored")),
        ("router_settings_override", text("ignored")),
    ]);
    data.insert(key.to_owned(), text("caller"));
    let prepared = route
        .prepare(EvalCallKind::CreateEval, data.clone(), None)
        .unwrap();
    assert_eq!(prepared, data);
    assert!(blocked.calls().is_empty());
}

#[rstest]
#[case::api_key("api_key", EvalCallKind::CreateEval, "acreate_eval")]
#[case::api_base("api_base", EvalCallKind::CreateRun, "acreate_run")]
fn api_key_or_base_with_router_is_router_method_missing(
    #[case] key: &str,
    #[case] kind: EvalCallKind,
    #[case] expected_method: &str,
) {
    let deployments = Arc::new(FakeDeployments::default());
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let mut data = data_for("gpt-4o");
    data.insert(key.to_owned(), text("caller"));
    let error = route.prepare(kind, data, None).unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.error_type(), Some("invalid_request_error"));
    assert_eq!(error.code(), Some("400"));
    assert_eq!(
        error.to_string(),
        format!("'Router' object has no attribute '{expected_method}'")
    );
    assert_eq!(error.http_detail(), None);
    assert!(error.model_not_found().is_none());
    assert!(blocked.calls().is_empty());
    assert!(deployments.id_calls().is_empty());
    assert!(deployments.group_calls().is_empty());
}

#[test]
fn user_config_without_router_is_router_method_missing() {
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), Some("cli-model".to_owned()));
    let mut data = data_for("gpt-4o");
    data.insert(
        "user_config".to_owned(),
        JsonValue::Object(map(&[("redis_host", text("127.0.0.1"))])),
    );
    data.insert(
        "router_settings_override".to_owned(),
        JsonValue::Object(map(&[("timeout", JsonValue::from(30_u64))])),
    );
    let error = route
        .prepare(EvalCallKind::GetEval, data, None)
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.error_type(), Some("invalid_request_error"));
    assert_eq!(error.code(), Some("400"));
    assert_eq!(
        error.to_string(),
        "'Router' object has no attribute 'aget_eval'"
    );
    assert_eq!(error.http_detail(), None);
    assert!(error.model_not_found().is_none());
    assert!(blocked.calls().is_empty());
}

#[test]
fn user_config_with_router_is_router_method_missing() {
    let deployments = Arc::new(FakeDeployments::new(
        Some(map(&[("api_key", text("sk-id"))])),
        None,
    ));
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let mut data = data_for("blocked-model");
    data.insert("user_config".to_owned(), JsonValue::Object(JsonMap::new()));
    let error = route
        .prepare(EvalCallKind::UpdateEval, data, None)
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.error_type(), Some("invalid_request_error"));
    assert_eq!(error.code(), Some("400"));
    assert_eq!(
        error.to_string(),
        "'Router' object has no attribute 'aupdate_eval'"
    );
    assert_eq!(error.http_detail(), None);
    assert!(blocked.calls().is_empty());
    assert!(deployments.id_calls().is_empty());
    assert!(deployments.group_calls().is_empty());
}

#[test]
fn router_settings_override_without_router_removes_key_and_copies_missing_settings() {
    let mut data = map(&[
        ("model", text("missing-model")),
        ("timeout", text("caller-timeout")),
    ]);
    data.insert(
        "router_settings_override".to_owned(),
        JsonValue::Object(all_override_settings()),
    );
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), None);
    let prepared = route.prepare(EvalCallKind::ListRuns, data, None).unwrap();
    let mut expected = all_override_settings();
    expected.remove("timeout");
    expected.remove("unrelated");
    expected.insert("model".to_owned(), text("missing-model"));
    expected.insert("timeout".to_owned(), text("caller-timeout"));
    assert_eq!(prepared, expected);
    assert!(blocked.calls().is_empty());
}

#[test]
fn router_settings_override_with_router_is_router_method_missing() {
    let deployments = Arc::new(FakeDeployments::new(
        Some(map(&[("api_key", text("sk-id"))])),
        None,
    ));
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let mut data = data_for("blocked-model");
    data.insert(
        "router_settings_override".to_owned(),
        JsonValue::Object(map(&[("timeout", text("30"))])),
    );
    let error = route
        .prepare(EvalCallKind::CreateRun, data, None)
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.error_type(), Some("invalid_request_error"));
    assert_eq!(error.code(), Some("400"));
    assert_eq!(
        error.to_string(),
        "'Router' object has no attribute 'acreate_run'"
    );
    assert_eq!(error.http_detail(), None);
    assert!(blocked.calls().is_empty());
    assert!(deployments.id_calls().is_empty());
    assert!(deployments.group_calls().is_empty());
}

#[rstest]
#[case::without_team(None)]
#[case::with_team(Some("team-1"))]
fn blocked_model_with_router_is_permission_denied(#[case] team_id: Option<&str>) {
    let deployments = Arc::new(FakeDeployments::new(
        Some(map(&[("api_key", text("sk-id"))])),
        None,
    ));
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let error = route
        .prepare(EvalCallKind::CreateRun, data_for("blocked-model"), team_id)
        .unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(error.to_string(), "Model is blocked");
    assert_eq!(error.error_type(), None);
    assert_eq!(error.code(), None);
    assert_eq!(error.http_detail(), None);
    assert!(error.model_not_found().is_none());
    match &error {
        EvalRouteError::Blocked(blocked_error) => assert_eq!(blocked_error.model, "blocked-model"),
        EvalRouteError::NotFound(_) | EvalRouteError::RouterMethodMissing { .. } => {
            panic!("expected a blocked error")
        }
    }
    assert_eq!(
        blocked.calls(),
        vec![("blocked-model".to_owned(), team_id.map(str::to_owned))]
    );
    assert!(deployments.id_calls().is_empty());
    assert!(deployments.group_calls().is_empty());
}

#[test]
fn credentials_found_by_id_merge_over_the_callers_data() {
    let id_credentials = map(&[
        ("api_key", text("sk-id")),
        ("api_base", text("https://id.example/v1")),
    ]);
    let group_credentials = map(&[
        ("model", text("openai/group-model")),
        ("api_key", text("sk-group")),
    ]);
    let deployments = Arc::new(FakeDeployments::new(
        Some(id_credentials),
        Some(group_credentials),
    ));
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let data = map(&[("model", text("group-name")), ("input", text("kept"))]);
    let prepared = route.prepare(EvalCallKind::CreateEval, data, None).unwrap();
    let expected = map(&[
        ("model", text("group-name")),
        ("input", text("kept")),
        ("api_key", text("sk-id")),
        ("api_base", text("https://id.example/v1")),
    ]);
    assert_eq!(prepared, expected);
    assert_eq!(deployments.id_calls(), vec!["group-name".to_owned()]);
    assert!(deployments.group_calls().is_empty());
    assert_eq!(
        blocked.calls(),
        vec![("group-name".to_owned(), None::<String>)]
    );
}

#[rstest]
#[case::missing_id(None)]
#[case::empty_id(Some(JsonMap::new()))]
fn group_params_are_used_when_the_id_lookup_is_missing_or_empty(#[case] by_id: Option<JsonMap>) {
    let group_credentials = map(&[
        ("model", text("openai/deployment-model")),
        ("api_key", text("sk-group")),
        ("api_base", text("https://group.example/v1")),
    ]);
    let deployments = Arc::new(FakeDeployments::new(by_id, Some(group_credentials)));
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let data = map(&[("model", text("caller-model")), ("extra", text("kept"))]);
    let prepared = route.prepare(EvalCallKind::ListEvals, data, None).unwrap();
    let expected = map(&[
        ("model", text("openai/deployment-model")),
        ("extra", text("kept")),
        ("api_key", text("sk-group")),
        ("api_base", text("https://group.example/v1")),
    ]);
    assert_eq!(prepared, expected);
    assert_eq!(deployments.id_calls(), vec!["caller-model".to_owned()]);
    assert_eq!(deployments.group_calls(), vec!["caller-model".to_owned()]);
    assert_eq!(
        blocked.calls(),
        vec![("caller-model".to_owned(), None::<String>)]
    );
}

#[rstest]
#[case::no_group_params(None, None)]
#[case::empty_group_params(Some(JsonMap::new()), Some(JsonMap::new()))]
#[case::empty_id_and_no_group(Some(JsonMap::new()), None)]
fn missing_or_empty_deployment_params_leave_data_unchanged(
    #[case] by_id: Option<JsonMap>,
    #[case] by_group: Option<JsonMap>,
) {
    let deployments = Arc::new(FakeDeployments::new(by_id, by_group));
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let data = map(&[("model", text("caller-model")), ("extra", text("kept"))]);
    let prepared = route
        .prepare(EvalCallKind::DeleteRun, data.clone(), None)
        .unwrap();
    assert_eq!(prepared, data);
    assert_eq!(deployments.id_calls(), vec!["caller-model".to_owned()]);
    assert_eq!(deployments.group_calls(), vec!["caller-model".to_owned()]);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(text("")))]
#[case::null(Some(JsonValue::Null))]
#[case::number(Some(JsonValue::from(7_u64)))]
fn no_model_with_router_returns_data_unchanged(#[case] model: Option<JsonValue>) {
    let deployments = Arc::new(FakeDeployments::new(
        Some(map(&[("api_key", text("sk-id"))])),
        Some(map(&[("model", text("openai/group-model"))])),
    ));
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        None,
    );
    let mut data = map(&[("eval_id", text("eval-1"))]);
    if let Some(value) = model {
        data.insert("model".to_owned(), value);
    }
    let prepared = route
        .prepare(EvalCallKind::GetRun, data.clone(), None)
        .unwrap();
    assert_eq!(prepared, data);
    assert!(blocked.calls().is_empty());
    assert!(deployments.id_calls().is_empty());
    assert!(deployments.group_calls().is_empty());
}

#[test]
fn user_model_does_not_bypass_the_router_branch() {
    let group_credentials = map(&[
        ("model", text("openai/routed-model")),
        ("api_key", text("sk-group")),
    ]);
    let deployments = Arc::new(FakeDeployments::new(None, Some(group_credentials)));
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(
        Some(deployments_port(&deployments)),
        blocked_port(&blocked),
        Some("cli-model".to_owned()),
    );
    let prepared = route
        .prepare(EvalCallKind::CreateEval, data_for("caller-model"), None)
        .unwrap();
    assert_eq!(prepared.get("model"), Some(&text("openai/routed-model")));
    assert_eq!(prepared.get("api_key"), Some(&text("sk-group")));
    assert_eq!(deployments.group_calls(), vec!["caller-model".to_owned()]);
    assert_eq!(
        blocked.calls(),
        vec![("caller-model".to_owned(), None::<String>)]
    );
}

#[test]
fn without_router_with_user_model_returns_data_unchanged() {
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), Some("cli-model".to_owned()));
    let data = map(&[
        ("model", text("missing-model")),
        ("eval_id", text("eval-1")),
    ]);
    let prepared = route
        .prepare(EvalCallKind::DeleteEval, data.clone(), None)
        .unwrap();
    assert_eq!(prepared, data);
    assert!(blocked.calls().is_empty());
}

#[test]
fn without_router_and_without_user_model_is_not_found() {
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), None);
    let error = route
        .prepare(EvalCallKind::GetEval, data_for("missing-model"), None)
        .unwrap_err();
    let expected = ProxyModelNotFoundError::new("/evals/{eval_id}", "missing-model", true);
    assert_eq!(error.status(), 400);
    assert_eq!(error.error_type(), None);
    assert_eq!(error.code(), None);
    assert_eq!(error.to_string(), expected.detail.error);
    assert_eq!(
        error.http_detail(),
        Some(JsonValue::Object(map(&[(
            "error",
            text(expected.detail.error.as_str())
        )])))
    );
    let not_found = error.model_not_found().unwrap();
    assert_eq!(
        not_found.spend_log_error_message,
        expected.spend_log_error_message
    );
    assert!(not_found.retryable_with_model_read_through);
    assert!(blocked.calls().is_empty());
}

#[rstest]
#[case::absent(None)]
#[case::null(Some(JsonValue::Null))]
#[case::number(Some(JsonValue::from(4_u64)))]
fn not_found_uses_an_empty_model_when_the_model_is_not_text(#[case] model: Option<JsonValue>) {
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), None);
    let mut data = map(&[("eval_id", text("eval-1"))]);
    if let Some(value) = model {
        data.insert("model".to_owned(), value);
    }
    let error = route
        .prepare(EvalCallKind::ListRuns, data, None)
        .unwrap_err();
    let expected = ProxyModelNotFoundError::new("/evals/{eval_id}/runs", "", true);
    assert_eq!(error.status(), 400);
    assert_eq!(error.to_string(), expected.detail.error);
    assert_eq!(
        error.http_detail(),
        Some(JsonValue::Object(map(&[(
            "error",
            text(expected.detail.error.as_str())
        )])))
    );
}

#[rstest]
#[case::create_eval(
    EvalCallKind::CreateEval,
    RouteType::CreateEval,
    "acreate_eval",
    "/evals"
)]
#[case::list_evals(EvalCallKind::ListEvals, RouteType::ListEvals, "alist_evals", "/evals")]
#[case::get_eval(
    EvalCallKind::GetEval,
    RouteType::GetEval,
    "aget_eval",
    "/evals/{eval_id}"
)]
#[case::update_eval(
    EvalCallKind::UpdateEval,
    RouteType::UpdateEval,
    "aupdate_eval",
    "/evals/{eval_id}"
)]
#[case::delete_eval(
    EvalCallKind::DeleteEval,
    RouteType::DeleteEval,
    "adelete_eval",
    "/evals/{eval_id}"
)]
#[case::cancel_eval(
    EvalCallKind::CancelEval,
    RouteType::CancelEval,
    "acancel_eval",
    "/evals/{eval_id}/cancel"
)]
#[case::create_run(
    EvalCallKind::CreateRun,
    RouteType::CreateRun,
    "acreate_run",
    "/evals/{eval_id}/runs"
)]
#[case::list_runs(
    EvalCallKind::ListRuns,
    RouteType::ListRuns,
    "alist_runs",
    "/evals/{eval_id}/runs"
)]
#[case::get_run(
    EvalCallKind::GetRun,
    RouteType::GetRun,
    "aget_run",
    "/evals/{eval_id}/runs/{run_id}"
)]
#[case::cancel_run(
    EvalCallKind::CancelRun,
    RouteType::CancelRun,
    "acancel_run",
    "/evals/{eval_id}/runs/{run_id}/cancel"
)]
#[case::delete_run(
    EvalCallKind::DeleteRun,
    RouteType::DeleteRun,
    "adelete_run",
    "/evals/{eval_id}/runs/{run_id}"
)]
fn kind_route_type_endpoint_and_not_found_text(
    #[case] kind: EvalCallKind,
    #[case] expected_route_type: RouteType,
    #[case] route_name: &str,
    #[case] endpoint: &str,
) {
    assert_eq!(kind.route_type(), expected_route_type);
    assert_eq!(<&'static str>::from(kind.route_type()), route_name);
    assert_eq!(kind.endpoint(), endpoint);
    let blocked = Arc::new(FakeBlocked::new(true));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), None);
    let error = route
        .prepare(kind, data_for("missing-model"), None)
        .unwrap_err();
    let expected = ProxyModelNotFoundError::new(endpoint, "missing-model", true);
    assert_eq!(error.status(), 400);
    assert_eq!(error.to_string(), expected.detail.error);
    assert_eq!(
        error.http_detail(),
        Some(JsonValue::Object(map(&[(
            "error",
            text(expected.detail.error.as_str())
        )])))
    );
    let not_found = error.model_not_found().unwrap();
    assert_eq!(
        not_found.spend_log_error_message,
        expected.spend_log_error_message
    );
    assert!(not_found.retryable_with_model_read_through);
    assert!(blocked.calls().is_empty());
}

#[rstest]
#[case::create_eval(EvalCallKind::CreateEval, "acreate_eval")]
#[case::list_evals(EvalCallKind::ListEvals, "alist_evals")]
#[case::get_eval(EvalCallKind::GetEval, "aget_eval")]
#[case::update_eval(EvalCallKind::UpdateEval, "aupdate_eval")]
#[case::delete_eval(EvalCallKind::DeleteEval, "adelete_eval")]
#[case::cancel_eval(EvalCallKind::CancelEval, "acancel_eval")]
#[case::create_run(EvalCallKind::CreateRun, "acreate_run")]
#[case::list_runs(EvalCallKind::ListRuns, "alist_runs")]
#[case::get_run(EvalCallKind::GetRun, "aget_run")]
#[case::cancel_run(EvalCallKind::CancelRun, "acancel_run")]
#[case::delete_run(EvalCallKind::DeleteRun, "adelete_run")]
fn router_method_missing_names_the_route_type(
    #[case] kind: EvalCallKind,
    #[case] route_name: &str,
) {
    let blocked = Arc::new(FakeBlocked::new(false));
    let route = EvalCallRoute::new(None, blocked_port(&blocked), None);
    let mut data = data_for("gpt-4o");
    data.insert("user_config".to_owned(), JsonValue::Object(JsonMap::new()));
    let error = route.prepare(kind, data, None).unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.error_type(), Some("invalid_request_error"));
    assert_eq!(error.code(), Some("400"));
    assert_eq!(
        error.to_string(),
        format!("'Router' object has no attribute '{route_name}'")
    );
    assert_eq!(error.http_detail(), None);
    assert!(error.model_not_found().is_none());
    assert!(blocked.calls().is_empty());
}
