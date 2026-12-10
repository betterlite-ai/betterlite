#![cfg(test)]

use super::{Clock, Ports};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::{ProviderIdentity, ResolvedModel};
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_sdk::completion_call::ports::{ModelFacts as _, Sleeper as _};
use betterlite_sdk::completion_request::args::JsonObject;
use betterlite_sdk::completion_request::call::PreparedTimeout;
use betterlite_sdk::completion_request::ports::{
    CompletionTimeout as _, PromptManagement as _, PromptRequest, TimeoutRequest,
};
use chrono::Utc;
use rstest::rstest;
use std::future::Future as _;
use std::task::{Context, Waker};
use std::time::{Duration, Instant};
use tokio::time::{Instant as TokioInstant, advance};
use uuid::Uuid;

fn ports() -> Ports {
    Ports {
        resolved: ResolvedModel {
            model: "gpt-4o-mini".to_owned(),
            provider: ProviderIdentity::Known(ProviderId::Openai),
            api_key: None,
            api_base: None,
        },
    }
}
#[test]
fn clock_returns_fresh_ids_and_time() {
    let clock = Clock {
        started: Instant::now().checked_sub(Duration::from_secs(2)).unwrap(),
    };
    assert_eq!(
        Uuid::parse_str(&clock.next_call_id())
            .unwrap()
            .get_version_num(),
        4
    );
    assert_ne!(clock.next_call_id(), clock.next_call_id());
    let before = Utc::now().fixed_offset();
    let now = clock.now();
    assert!(now >= before && now <= Utc::now().fixed_offset());
    assert!(clock.monotonic() >= Duration::from_secs(2));
}
#[test]
fn probe_ports_disable_extras() {
    let ports = ports();
    assert!(ports.model_info("gpt-4o-mini", "openai").is_none());
    assert!(!ports.should_run(None, &JsonObject::new(), None));
    let request = TimeoutRequest {
        model_timeout: None,
        timeout: None,
        request_timeout: None,
        configured_request_timeout: None,
        custom_llm_provider: "openai",
    };
    assert_eq!(
        ports.resolve(&request).unwrap(),
        PreparedTimeout::Seconds(30.0)
    );
}
#[tokio::test(start_paused = true)]
async fn sleeper_observes_duration() {
    let ports = ports();
    let sleeper = ports.sleep(Duration::from_secs(2));
    tokio::pin!(sleeper);
    assert!(
        sleeper
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let start = TokioInstant::now();
    advance(Duration::from_secs(2)).await;
    sleeper.await;
    assert_eq!(start.elapsed(), Duration::from_secs(2));
}
#[rstest]
#[case::sync(false)]
#[case::asynchronous(true)]
#[tokio::test]
async fn managed_prompts_are_refused(#[case] asynchronous: bool) {
    let ports = ports();
    let request = PromptRequest {
        model: "gpt-4o-mini".to_owned(),
        messages: Vec::new(),
        non_default_params: JsonObject::new(),
        prompt_id: Some("managed".to_owned()),
        prompt_variables: None,
        prompt_label: None,
        prompt_version: None,
    };
    let result = if asynchronous {
        ports.async_completion_prompt(request).await
    } else {
        ports.get_chat_completion_prompt(request).await
    };
    assert_eq!(result.unwrap_err().status_code, 400);
}
