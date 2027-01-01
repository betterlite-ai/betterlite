#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::{
    FakeDispatch, FakeRouting, Flag, dispatch_port, empty_routing, object, routing_port,
    routing_with_groups, text,
};
use crate::app::inference::chat_stream::tests::logging_state;
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::user_config::UserConfigRouting;
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};

type Recorded = (
    &'static str,
    JsonValue,
    JsonMap,
    Option<Arc<Mutex<LoggingState>>>,
);

// records each call and answers its data back
#[derive(Default)]
pub(super) struct FakeUserConfig {
    calls: Mutex<Vec<Recorded>>,
}

#[async_trait]
impl UserConfigRouting for FakeUserConfig {
    async fn route(
        &self,
        route_type: &'static str,
        user_config: JsonValue,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let recorded = (route_type, user_config, data.clone(), logging);
        self.calls.lock().unwrap().push(recorded);
        Ok(MessagesOutcome::Message {
            body: data,
            hidden: JsonMap::new(),
        })
    }
}

struct Ports {
    dispatch: Arc<FakeDispatch>,
    routing: Option<Arc<FakeRouting>>,
    user_config: Arc<FakeUserConfig>,
}

impl Ports {
    fn over(routing: Option<FakeRouting>) -> Self {
        Self {
            dispatch: Arc::new(FakeDispatch::default()),
            routing: routing.map(Arc::new),
            user_config: Arc::new(FakeUserConfig::default()),
        }
    }

    fn steps(&self, route_type: &'static str) -> MessagesCallSteps {
        let parts = MessagesCallParts {
            dispatch: dispatch_port(Arc::clone(&self.dispatch)),
            routing: self.routing.clone().map(routing_port),
            read_through: None,
            mock: MockTestingParams { allowed: false },
            user_model: None,
            user_config: Arc::<FakeUserConfig>::clone(&self.user_config),
        };
        MessagesCallSteps::new(route_type, parts)
    }

    fn user_config_calls(&self) -> Vec<Recorded> {
        self.user_config.calls.lock().unwrap().clone()
    }

    fn router_calls(&self) -> usize {
        self.routing.as_ref().map_or(0_usize, |routing| {
            routing.router_calls.lock().unwrap().len()
        })
    }
}

fn user_config() -> JsonValue {
    JsonValue::Object(object(&[("model_list", JsonValue::Array(Vec::new()))]))
}

// the body every route type's required params accept, with user_config and the extra fields
fn body(extra: &[(&str, JsonValue)]) -> JsonMap {
    let mut data = object(&[
        ("model", text("client-model")),
        ("messages", JsonValue::Array(Vec::new())),
        ("input", text("hi")),
        ("user_config", user_config()),
    ]);
    data.extend(object(extra));
    data
}

#[rstest]
#[case::messages("anthropic_messages")]
#[case::chat("acompletion")]
#[case::responses("aresponses")]
#[case::generate_content("agenerate_content")]
#[case::vector_file("avector_store_file_create")]
#[tokio::test]
async fn a_user_config_body_reaches_the_port_without_user_config(#[case] route_type: &'static str) {
    let ports = Ports::over(Some(routing_with_groups(&["client-model"])));
    let logging = Arc::new(Mutex::new(logging_state()));
    let steps = ports.steps(route_type);
    steps.call(body(&[]), false, Some(&logging)).await.unwrap();
    let calls = ports.user_config_calls();
    let [(routed, config, data, handle)] = calls.as_slice() else {
        panic!("the port ran {} times", calls.len());
    };
    assert_eq!(*routed, route_type);
    assert_eq!(*config, user_config());
    let mut expected = body(&[]);
    expected.remove("user_config");
    assert_eq!(*data, expected);
    assert!(
        handle
            .as_ref()
            .is_some_and(|held| Arc::ptr_eq(held, &logging))
    );
    assert_eq!(ports.router_calls(), 0_usize);
    assert!(ports.dispatch.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::api_key("api_key")]
#[case::api_base("api_base")]
#[tokio::test]
async fn an_api_key_or_base_wins_over_user_config(#[case] credential: &str) {
    let ports = Ports::over(Some(empty_routing()));
    let data = body(&[(credential, text("client-credential"))]);
    ports
        .steps("acompletion")
        .call(data, false, None)
        .await
        .unwrap();
    assert!(ports.user_config_calls().is_empty());
    assert_eq!(ports.router_calls(), 1_usize);
}

#[tokio::test]
async fn the_branch_runs_with_no_proxy_router() {
    let ports = Ports::over(None);
    let steps = ports.steps("anthropic_messages");
    steps.call(body(&[]), false, None).await.unwrap();
    assert_eq!(ports.user_config_calls().len(), 1_usize);
    assert!(ports.dispatch.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn router_settings_override_is_not_merged_into_the_data() {
    let ports = Ports::over(Some(empty_routing()));
    let settings = object(&[("num_retries", JsonValue::from(2_i64))]);
    let data = body(&[("router_settings_override", JsonValue::Object(settings))]);
    ports
        .steps("acompletion")
        .call(data, false, None)
        .await
        .unwrap();
    let calls = ports.user_config_calls();
    let [(_, _, sent, _)] = calls.as_slice() else {
        panic!("the port ran {} times", calls.len());
    };
    assert!(sent.contains_key("router_settings_override"));
    assert!(!sent.contains_key("num_retries"));
    assert_eq!(ports.router_calls(), 0_usize);
}

#[tokio::test]
async fn the_blocked_model_check_comes_after_user_config() {
    let mut routing = empty_routing();
    routing.blocked = Flag(true);
    let ports = Ports::over(Some(routing));
    let steps = ports.steps("acompletion");
    steps.call(body(&[]), false, None).await.unwrap();
    assert_eq!(ports.user_config_calls().len(), 1_usize);
    let queried = ports
        .routing
        .as_ref()
        .map(|routing| routing.blocked_queries.lock().unwrap().len());
    assert_eq!(queried, Some(0_usize));
}
