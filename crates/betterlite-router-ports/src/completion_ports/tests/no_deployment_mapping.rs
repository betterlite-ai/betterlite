use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::rpm::RateLimited;
use betterlite_router::static_eligibility::tokens::ContextWindowExceeded;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, NoDeploymentFacts, RouterError,
};
use rstest::rstest;

use super::routes::{pick, plain_config};
use super::support::{Cooling, Services, chat_request, cooled_walk, two_deployments, with_backup};
use crate::completion_ports::error_classes::selection_error;

// RouterRateLimitError is a plain exception: the class carries no status, the facts carry the type and the cooldown time
#[rstest]
#[case::all_cooling(&["dep-a", "dep-b"], "all_deployments_in_cooldown")]
#[case::rate_limited(&[], "rate_limit_error")]
#[tokio::test]
async fn no_deployment_selection_keeps_type_and_cooldown_time(
    #[case] cooling: &[&str],
    #[case] error_type: &str,
    #[values(true, false)] checks: bool,
) {
    let mut config = plain_config();
    config.enable_pre_call_checks = checks;
    let ids = cooling.iter().map(|id| (*id).to_owned()).collect();
    config.services = Arc::new(Cooling(ids));
    let error = pick(two_deployments(), config, "chat").await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("No deployments available for selected model, Try again in 5.0 seconds.")
    );
    assert!(
        error
            .to_string()
            .contains(&format!("pre-call-checks={checks},"))
    );
    assert!(matches!(error.class, ErrorClass::Unclassified(_)));
    assert_eq!(
        error.no_deployment,
        Some(Box::new(NoDeploymentFacts {
            error_type: error_type.to_owned(),
            cooldown_time: 5.0_f64,
        }))
    );
}

#[test]
fn no_deployment_mapping_keeps_the_message_and_a_fractional_cooldown() {
    let exhausted = NoDeployment::new(
        String::from("chat"),
        12.5_f64,
        true,
        vec![String::from("dep-a")],
        vec![String::from("dep-a")],
    );
    let message = exhausted.to_string();
    let error = selection_error(RoutingError::NoDeployment(exhausted), Some("chat"));
    assert_eq!(error.to_string(), message);
    assert!(message.contains("Try again in 12.5 seconds."));
    assert_eq!(
        error.no_deployment,
        Some(Box::new(NoDeploymentFacts {
            error_type: String::from("all_deployments_in_cooldown"),
            cooldown_time: 12.5_f64,
        }))
    );
    assert!(matches!(error.class, ErrorClass::Unclassified(_)));
}

#[test]
fn no_deployment_mapping_leaves_other_routing_errors_alone() {
    let model = String::from("chat");
    let error = selection_error(
        RoutingError::Catalog(CatalogLookupError::NoHealthyDeployments { model }),
        Some("chat"),
    );
    assert_eq!(error.no_deployment, None);
    assert_eq!(error.class.metadata().status_code, 400);
}

// RouterRateLimitErrorBasic is a plain ValueError: its message, no status and no cooldown facts
#[test]
fn basic_rpm_rate_limit_is_a_plain_error() {
    let limited = RateLimited {
        model: String::from("chat"),
    };
    let error = selection_error(
        RoutingError::Eligibility(EligibilityError::RateLimited(limited)),
        Some("chat"),
    );
    assert_eq!(
        error.to_string(),
        "No deployments available for selected model."
    );
    assert_eq!(error.no_deployment, None);
    assert!(matches!(error.class, ErrorClass::Unclassified(_)));
}

// _pre_call_checks' ContextWindowExceededError: the pre-call message, the requested model and llm_provider ""
#[test]
fn context_window_eligibility_is_a_context_window_error() {
    let exceeded = ContextWindowExceeded {
        causes: String::from("Model=openai/gpt-4o, Max Input Tokens=1200, Got=1600"),
    };
    let message = format!("litellm._pre_call_checks: {exceeded}");
    let error = selection_error(
        RoutingError::Eligibility(EligibilityError::ContextWindow(exceeded)),
        Some("chat"),
    );
    assert_eq!(error.to_string(), message);
    let metadata = error.class.metadata();
    assert_eq!(metadata.status_code, 400);
    assert_eq!(metadata.model.as_deref(), Some("chat"));
    assert_eq!(metadata.provider.as_deref(), Some(""));
    assert!(matches!(error.class, ErrorClass::ContextWindowExceeded(_)));
}

struct Failing(RouterError);

#[async_trait]
impl AsyncAttempt for Failing {
    async fn call(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(self.0.clone())
    }
}

fn cooled_group() -> RouterError {
    let exhausted = NoDeployment::new(
        String::from("chat"),
        7.5_f64,
        false,
        vec![String::from("dep-a"), String::from("dep-b")],
        vec![String::from("dep-a"), String::from("dep-b")],
    );
    selection_error(RoutingError::NoDeployment(exhausted), Some("chat"))
}

// the walk hands back only the failed attempt's class, so the facts have to be put back on the error it returns
#[rstest]
#[case::cooled_group(cooled_group(), true)]
#[case::plain_failure(RouterError::from("the deployment failed"), false)]
#[tokio::test]
async fn no_deployment_survives_the_fallback_walk(
    #[case] failure: RouterError,
    #[case] keeps_facts: bool,
) {
    let run = FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    };
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(Failing(failure.clone()));
    let error = cooled_walk(two_deployments(), Arc::new(Services))
        .run(Box::new(run), attempt)
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), failure.to_string());
    assert_eq!(error.no_deployment.is_some(), keeps_facts);
    assert_eq!(error.no_deployment, failure.no_deployment);
}

struct NoDeploymentThenSuccess;

#[async_trait]
impl AsyncAttempt for NoDeploymentThenSuccess {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        if request.get("model") == Some(&Json::Text(String::from("chat"))) {
            return Err(cooled_group());
        }
        let body = JsonObject::from([("model".to_owned(), request["model"].clone())]);
        Ok(AsyncAnswer::Response(Box::new(Json::Object(body))))
    }
}

#[tokio::test]
async fn no_deployment_fallback_error_header_keeps_type_when_fallback_succeeds() {
    let mut request = chat_request("chat");
    request.insert(String::from("include_fallback_errors"), Json::Bool(true));
    let run = FallbackRun {
        request,
        fallbacks: Json::List(vec![Json::Text(String::from("backup"))]),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: true,
        caller: None,
    };
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(NoDeploymentThenSuccess);
    let answer = cooled_walk(with_backup(), Arc::new(Services))
        .run(Box::new(run), attempt)
        .await
        .unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("the backup deployment returns a response");
    };
    let Json::Object(fields) = *body else {
        panic!("the response body is an object");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("the successful fallback carries hidden response headers");
    };
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("the successful fallback carries additional headers");
    };
    let Some(Json::Text(encoded)) = headers.get("x-litellm-fallback-errors") else {
        panic!("the requested fallback error header is present");
    };
    let Json::List(errors) = serde_json::from_str::<Json>(encoded).unwrap() else {
        panic!("the fallback error header is a JSON list");
    };
    let Some(Json::Object(error)) = errors.first() else {
        panic!("the header contains the original no-deployment error");
    };
    assert_eq!(
        error.get("type"),
        Some(&Json::Text(String::from("all_deployments_in_cooldown")))
    );
}
