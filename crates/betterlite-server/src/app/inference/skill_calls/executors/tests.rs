#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use rstest::rstest;
use tokio::task::JoinSet;

use super::{BLOBS_KEY, blank};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::skill_calls::error::SkillCallError;
use crate::app::inference::skill_calls::pipeline::SkillOperation;
use crate::app::inference::skill_calls::{Blobs, SkillArgs, SkillCalls};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const LIST: &str = r#"{"data":[],"next_page":null,"has_more":false}"#;
const MODELS: &str = "model_list: [{model_name: claude-account-1, litellm_params: {model: anthropic/claude-sonnet-4-5, api_key: sk-account-1}}]\n";

fn state() -> Arc<ServerState> {
    let lookup = BTreeMap::from([("ANTHROPIC_API_KEY".to_owned(), "config-key".to_owned())]);
    let config = ConfigLoader { lookup }.load(MODELS).unwrap();
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    let handle = &state.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    state
}

fn request(call_type: &str, fields: &[(&str, &str)]) -> GenericRequest {
    let mut args = RequestMap::new();
    for (name, value) in fields {
        args.insert((*name).to_owned(), Json::Text((*value).to_owned()));
    }
    GenericRequest {
        call_type: call_type.to_owned(),
        args,
        logging: None,
        caller: None,
    }
}

async fn finished(serving: Serving) -> Request {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || serving.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

#[rstest]
#[case::create("acreate_skill")]
#[case::list("alist_skills")]
#[case::get("aget_skill")]
#[case::delete("adelete_skill")]
fn the_router_lists_the_skill_executor(#[case] name: &str) {
    let calls = router_calls(&state()).unwrap();
    calls.call_types.executors.executor(name).unwrap();
}

#[tokio::test]
async fn the_executor_uses_the_api_key_and_api_base_of_the_merged_arguments() {
    let mock = serve(
        reply("200 OK", &[("content-type", "application/json")], LIST),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", mock.address);
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("alist_skills").unwrap();
    let fields = [
        ("api_key", "sk-picked"),
        ("api_base", base.as_str()),
        ("custom_llm_provider", "anthropic"),
    ];
    let outcome = executor
        .call(request("alist_skills", &fields))
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(body)) = outcome else {
        panic!("a skill call answers a JSON object");
    };
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        panic!("the answer carries its hidden params");
    };
    assert_eq!(hidden.get("api_base"), Some(&Json::Text(base)));
    let sent = finished(mock).await;
    assert!(sent.line.starts_with("GET /v1/skills"), "{}", sent.line);
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("x-api-key: sk-picked"), "{}", sent.head);
}

#[tokio::test]
async fn a_create_whose_upload_is_gone_answers_the_handoffs_500() {
    let calls = router_calls(&state()).unwrap();
    let executor = calls
        .call_types
        .executors
        .executor("acreate_skill")
        .unwrap();
    let fields = [("display_title", "Demo"), (BLOBS_KEY, "gone:0")];
    let Err(error) = executor.call(request("acreate_skill", &fields)).await else {
        panic!("a missing upload fails the call");
    };
    let message = "missing upload for the requested file";
    assert!(error.to_string().contains(message), "{error}");
    assert_eq!(SkillCallError::from_class(error.class()).status, 500);
}

#[tokio::test]
async fn a_provider_failure_keeps_the_response_headers_it_answered_with() {
    let headers = [("content-type", "application/json"), ("retry-after", "42")];
    let mock = serve(
        reply(
            "429 Too Many Requests",
            &headers,
            r#"{"error":"slow down"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", mock.address);
    let calls = router_calls(&state()).unwrap();
    let executor = calls.call_types.executors.executor("alist_skills").unwrap();
    let fields = [
        ("api_key", "sk-picked"),
        ("api_base", base.as_str()),
        ("custom_llm_provider", "anthropic"),
    ];
    let Err(GenericError::Failed(failure)) = executor.call(request("alist_skills", &fields)).await
    else {
        panic!("a 429 fails the call");
    };
    let kept = failure.response_headers.as_ref().unwrap();
    assert_eq!(kept.get("retry-after"), Some("42"));
    finished(mock).await;
}

#[tokio::test]
async fn a_failure_keeps_a_set_cookie_beside_the_error_and_its_debug_hides_the_value() {
    let headers = [
        ("content-type", "application/json"),
        ("set-cookie", "session=sk-cookie-secret"),
    ];
    let mock = serve(
        reply("401 Unauthorized", &headers, r#"{"error":"no"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", mock.address);
    let state = state();
    let runtime = Runtime {
        start: Instant::now(),
    };
    let mut log = blank(&runtime, &state.redactor, "alist_skills", None).unwrap();
    let fields = [
        ("api_key", "sk-picked"),
        ("api_base", base.as_str()),
        ("custom_llm_provider", "anthropic"),
    ];
    let args: SkillArgs = fields
        .into_iter()
        .map(|(name, value)| (name.to_owned(), Json::Text(value.to_owned())))
        .collect();
    let calls = SkillCalls::new(&state);
    let listed = calls.call(SkillOperation::List, args, &mut log, Blobs::new());
    let Err(failure) = listed.await else {
        panic!("a 401 fails the call");
    };
    let shown = format!("{failure:?}");
    assert!(failure.source().unwrap().is::<SkillCallError>());
    assert!(!shown.contains("sk-cookie-secret"), "{shown}");
    assert!(shown.contains("set-cookie"), "{shown}");
    assert_eq!(failure.headers.0["set-cookie"], "session=sk-cookie-secret");
    assert_eq!(failure.error.status, 401);
    finished(mock).await;
}
