#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use rstest::rstest;
use tokio::task::JoinSet;

use super::video_ports;
use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};

fn upstream() -> Serving {
    let body =
        r#"{"object":"video","id":"video_1","status":"queued","created_at":1,"model":"sora-2"}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).unwrap()
}

// config.yaml lists the same model_name on the proxy mock; ConfigLoader joins a thread, so the state builds off the runtime
pub(in crate::app::inference::user_router) async fn proxy_source(
    name: &'static str,
    model: &'static str,
    proxy: SocketAddr,
) -> UserRouterSource {
    let config = format!(
        "model_list:
  - model_name: {name}
    litellm_params: {{model: {model}, api_key: sk-config, api_base: 'http://{proxy}/v1'}}
router_settings:
  num_retries: 0
general_settings:
  allow_client_side_credentials: true
  enforce_fallback_model_access: true
  enforce_fallback_budget: true"
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let variables = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "proxy-key".to_owned())]);
        let state = state_from(&config, &variables);
        let installed = state.shared.router.install_from_config(
            &state.config,
            false,
            RouterConstruction::default(),
        );
        assert!(installed.unwrap());
        state
    });
    UserRouterSource {
        state: tasks.join_next().await.unwrap().unwrap(),
    }
}

#[derive(Clone, Copy)]
pub(in crate::app::inference::user_router) enum Scenario {
    Primary,
    Restricted,
    Spent,
    Allowed,
}

impl Scenario {
    pub(in crate::app::inference::user_router) fn caller(self, name: &str) -> UserAPIKeyAuth {
        let grants = match self {
            Self::Restricted => format!(r#""models":["{name}"]"#),
            Self::Spent => format!(r#""models":["{name}","backup"],"spend":10,"max_budget":5"#),
            Self::Primary | Self::Allowed => format!(r#""models":["{name}","backup"]"#),
        };
        caller_through_key_stage(&format!(r#"{{"api_key":"hashed-key",{grants}}}"#))
            .principal
            .source_key
            .0
            .unwrap()
    }

    pub(in crate::app::inference::user_router) fn fields(
        self,
        data: &str,
        target: SocketAddr,
    ) -> Object {
        let mut fields: Object = serde_json::from_str(data).unwrap();
        // Inject the fixture URL at the SDK boundary, outside the user's router configuration.
        fields.insert(
            "api_base".to_owned(),
            JsonValue::String(format!("http://{target}/v1")),
        );
        if !matches!(self, Self::Primary) {
            fields.insert("mock_testing_fallbacks".to_owned(), JsonValue::Bool(true));
        }
        fields
    }

    pub(in crate::app::inference::user_router) async fn check(
        self,
        user: Serving,
        proxy: Serving,
        path: &str,
        body: &str,
    ) {
        assert!(matches!(
            captured(proxy).await,
            Err(FixtureError::NoRequest)
        ));
        let expected = match self {
            Self::Primary => "authorization: bearer sk-user",
            Self::Allowed => "authorization: bearer sk-backup",
            Self::Restricted | Self::Spent => {
                assert!(matches!(captured(user).await, Err(FixtureError::NoRequest)));
                return;
            }
        };
        let sent = captured(user).await.unwrap();
        assert_eq!(sent.line, format!("POST /v1/{path} HTTP/1.1"));
        assert!(sent.head.to_lowercase().contains(expected));
        assert!(sent.body.contains(body));
    }
}

pub(in crate::app::inference::user_router) fn document(name: &str, model: &str) -> Json {
    let config = format!(
        r#"{{
        "num_retries":0,"fallbacks":[{{"{name}":["backup"]}}],
        "model_list":[
            {{"model_name":"{name}","litellm_params":{{"model":"{model}","api_key":"sk-user"}}}},
            {{"model_name":"backup","litellm_params":{{"model":"{model}","api_key":"sk-backup"}}}}
        ]
    }}"#
    );
    serde_json::from_str(&config).unwrap()
}

#[rstest]
#[case::primary(Scenario::Primary)]
#[case::access_denied(Scenario::Restricted)]
#[case::over_budget(Scenario::Spent)]
#[case::allowed_fallback(Scenario::Allowed)]
#[tokio::test]
async fn video_port_generates_on_the_users_row(#[case] scenario: Scenario) {
    let user = upstream();
    let proxy = upstream();
    let source = proxy_source("movies", "openai/sora-2", proxy.address).await;
    let factory = video_ports(&source.state, &scenario.caller("movies"));
    let port = factory
        .for_config(document("movies", "openai/sora-2"))
        .await
        .unwrap();
    let args = VideoCallArgs {
        fields: scenario.fields(r#"{"model":"movies","prompt":"a red ball"}"#, user.address),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let result = port.avideo_generation("movies", args).await;
    if matches!(scenario, Scenario::Restricted | Scenario::Spent) {
        assert!(matches!(
            result.unwrap_err(),
            VideoRouterError::Mapped {
                class: ErrorClass::InternalServer(_),
                ..
            } | VideoRouterError::MappedWithHeaders {
                class: ErrorClass::InternalServer(_),
                ..
            }
        ));
    } else {
        let VideoReply::Json(video) = result.unwrap() else {
            panic!("expected a video object")
        };
        assert_eq!(video["status"], "queued");
    }
    scenario.check(user, proxy, "videos", "a red ball").await;
}

pub(in crate::app::inference::user_router) async fn refused<Port>(
    ports: &dyn UserRouterPorts<Port>,
    config: Json,
    param: &str,
    target: Serving,
) where
    Port: ?Sized + Send + Sync,
{
    let Err(refusal) = ports.for_config(config).await else {
        panic!("unsafe configuration accepted")
    };
    assert_eq!(refusal.status(), 400);
    assert!(
        matches!(refusal, UserConfigRefusal::Invalid {param: Some(field), ..} if field == param)
    );
    assert!(matches!(
        captured(target).await,
        Err(FixtureError::NoRequest)
    ));
}

pub(in crate::app::inference::user_router) fn redirect(
    model: &str,
    field: &str,
    target: SocketAddr,
) -> Json {
    let config = format!(
        r#"{{"model_list":[{{"model_name":"primary","litellm_params":{{"model":"{model}","{field}":"http://{target}/v1"}}}}]}}"#
    );
    serde_json::from_str(&config).unwrap()
}

#[rstest]
#[case::api_base("api_base")]
#[case::base_url("base_url")]
#[tokio::test]
async fn video_port_refuses_destination(#[case] field: &str) {
    let target = upstream();
    let source = proxy_source("primary", "openai/sora-2", target.address).await;
    let caller = master_caller().principal.source_key.0.unwrap();
    let factory = video_ports(&source.state, &caller);
    let config = redirect("openai/sora-2", field, target.address);
    refused(factory.as_ref(), config, field, target).await;
}

#[tokio::test]
async fn video_port_refuses_a_config_that_is_not_an_object() {
    let proxy = upstream();
    let source = proxy_source("movies", "openai/sora-2", proxy.address).await;
    let caller = master_caller().principal.source_key.0.unwrap();
    let factory = video_ports(&source.state, &caller);
    refused(
        factory.as_ref(),
        Json::Text("text".to_owned()),
        "user_config",
        proxy,
    )
    .await;
}
