#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_passthrough::passthrough_vertex_live::{
    LIVE_ENDPOINT, LiveFailurePort as _, LiveModelPort as _,
};
use futures_util::future::BoxFuture;

use super::{LiveFailureAdapter, LiveModelAdapter};
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::proxy_logging;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::{load_config, router_from_config};
use crate::router_views::RouterViews;

struct Seen {
    error: ProxyHookError,
    data: JsonMap,
    request_route: Option<String>,
    team_id: Option<String>,
    route: Option<String>,
}

#[derive(Default)]
struct Failures {
    seen: Mutex<Vec<Seen>>,
}

impl ProxyHooks for Failures {
    fn pre_call_hook<'call>(
        &'call self,
        _call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(ready(Ok(None)))
    }

    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(ready(Ok(())))
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(ready(Ok(call.response)))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        let FailureHookInput {
            request_data,
            error,
            key,
            route,
            ..
        } = input;
        let seen = Seen {
            error: error.clone(),
            data: request_data.clone(),
            request_route: key.request_route,
            team_id: key.team_id,
            route: route.map(str::to_owned),
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
        let replacement = HttpException {
            status: 418,
            detail: "replaced".to_owned(),
        };
        Box::pin(ready(Some(replacement)))
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(ready(BTreeMap::new()))
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

fn team_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "team_id".to_owned(),
        JsonData::String("team-live".to_owned()),
    )])))
    .unwrap()
}

#[test]
fn live_models_read_the_router_installed_later() {
    let handle = Arc::new(RouterHandle::default());
    let adapter = LiveModelAdapter {
        views: Arc::new(RouterViews {
            handle: Arc::clone(&handle),
        }),
    };
    assert!(adapter.model_list().is_empty());
    assert!(handle.install(router_from_config(&load_config(), false)));
    let listed = adapter.model_list();
    let router = handle.get().unwrap();
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let expected = router
        .catalog_queries(&snapshot, &indexes)
        .lookup
        .get_model_list(None, None)
        .unwrap();
    assert_eq!(listed, expected);
    let names: Vec<&str> = listed.iter().map(|row| row.model_name.as_str()).collect();
    assert!(names.contains(&"chat"));
    assert!(names.contains(&"chat-alias"));
}

#[tokio::test]
async fn live_failures_reach_the_hook_with_empty_data() {
    let harness = proxy_logging().unwrap();
    let failures = Arc::new(Failures::default());
    install_hooks_service(&harness.logging, Arc::<Failures>::clone(&failures));
    let adapter = LiveFailureAdapter {
        logging: Arc::clone(&harness.logging),
    };
    adapter
        .post_call_failure(&team_key(), "token refresh failed")
        .await;
    let seen = failures.seen.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(seen.len(), 1);
    let call = seen.first().unwrap();
    assert_eq!(
        call.error,
        ProxyHookError::Other("token refresh failed".to_owned())
    );
    assert!(call.data.is_empty());
    assert_eq!(call.request_route.as_deref(), Some(LIVE_ENDPOINT));
    assert_eq!(call.team_id.as_deref(), Some("team-live"));
    assert!(call.route.is_none());
}
