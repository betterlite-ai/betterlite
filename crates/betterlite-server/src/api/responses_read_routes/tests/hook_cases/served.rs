use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_models::decisions::Json;
use chrono::DateTime;
use rstest::rstest;

use super::{
    CallDetailsLogger, FakeProcessor, FakeReply, ResponsesProcessor, Rig, drain_tasks, get,
    guard_post_call, no_cache_store, read_state, record_successes, rig, router_for,
};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

pub(super) const SEEDED_START: &str = "2020-01-02T03:04:05+00:00";

// the hook's answer: two message items of output_text blocks, around items and blocks served_output_texts skips, and an item with no content and a block with null text that still validate
const REWRITTEN: &str = r#"{"id":"resp_hooked","model":null,"object":"response","created_at":1,"status":"completed","output":[
    {"type":"custom_item","content":[{"type":"output_text","text":"not a message "}]},
    {"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"none"},
    {"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[
        {"type":"output_text","text":"first ","annotations":[]},{"type":"refusal","refusal":"not output text"},
        {"type":"summary_text","text":"not output text "},{"type":"output_text","text":"and ","annotations":[]}]},
    {"type":"message","id":"msg_2","status":"completed","role":"assistant","content":[
        {"type":"output_text","text":null,"annotations":[]},{"type":"output_text","text":"second","annotations":[]}]}]}"#;

// the pre-call step, with the request's logging object started at a fixed instant
struct SeededStart {
    inner: Arc<dyn PreCall<MessagesKey>>,
}

#[async_trait]
impl PreCall<MessagesKey> for SeededStart {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut output = self.inner.pre_call(input).await?;
        output.logging.start_time = DateTime::parse_from_rfc3339(SEEDED_START).unwrap();
        let started = Json::Text(String::from(SEEDED_START));
        output
            .logging
            .model_call_details
            .insert(String::from("start_time"), started);
        Ok(output)
    }
}

// the read rig over a GET, with the seeded pre-call step in front of the route
pub(super) fn seeded_rig() -> Rig {
    let mut seeded = rig(FakeReply::Get, no_cache_store());
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&seeded.fake);
    let defaults = ModelDefaults::default();
    let (mut state, recorder) = read_state(&seeded.server, defaults, processor, no_cache_store());
    state.pre_call = Arc::new(SeededStart { inner: recorder });
    seeded.router = router_for(state);
    seeded
}

#[tokio::test]
async fn read_hooks_a_guarded_get_logs_the_output_texts_its_hook_served() {
    let rig = rig(FakeReply::Get, no_cache_store());
    guard_post_call(&rig.server.shared.proxy_logging, true);
    rig.test
        .hooks
        .set_success(Ok(serde_json::from_str(REWRITTEN).unwrap()));
    let logger = Arc::new(CallDetailsLogger::default());
    record_successes(&rig.server, &logger);
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&rig.server).await;
    let calls = logger.calls.lock().unwrap().clone();
    let [Some(call)] = calls.as_slice() else {
        panic!("the success log ran {} times", calls.len());
    };
    let served = Json::List(vec![Json::Text(String::from("first and second"))]);
    assert_eq!(call.call_details.get("served_output_texts"), Some(&served));
}

// a Responses object without output_text, an object of another kind, or a block whose type is null records no served texts
#[rstest]
#[case::empty_output(None)]
#[case::other_object(Some((r#""object":"response""#, r#""object":"list""#)))]
#[case::null_block_type(Some((
    r#"{"type":"refusal","refusal":"not output text"}"#,
    r#"{"type":null,"text":"x"}"#
)))]
#[tokio::test]
async fn read_hooks_a_get_whose_hook_served_no_output_text_records_none(
    #[case] rewrite: Option<(&str, &str)>,
) {
    let rig = rig(FakeReply::Get, no_cache_store());
    if let Some((from, to)) = rewrite {
        assert!(REWRITTEN.contains(from));
        let served = REWRITTEN.replace(from, to);
        rig.test
            .hooks
            .set_success(Ok(serde_json::from_str(&served).unwrap()));
    }
    let logger = Arc::new(CallDetailsLogger::default());
    record_successes(&rig.server, &logger);
    let answer = get(&rig).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&rig.server).await;
    let calls = logger.calls.lock().unwrap().clone();
    let [Some(call)] = calls.as_slice() else {
        panic!("the success log ran {} times", calls.len());
    };
    assert!(!call.call_details.contains_key("served_output_texts"));
}
