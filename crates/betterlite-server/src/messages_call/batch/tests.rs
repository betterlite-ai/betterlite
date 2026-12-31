#![cfg(test)]

use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::{BatchAnswer, BatchAnswers, BatchOutcome, BatchRouting, call_batch};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::steps::CallStepError;
use crate::messages_call::tests::{object, text};

#[derive(Default)]
struct FakeBatch {
    fastest: Mutex<Vec<JsonMap>>,
    lists: Mutex<Vec<(Vec<String>, JsonMap)>>,
}

impl FakeBatch {
    fn untouched(&self) -> bool {
        self.fastest.lock().unwrap().is_empty() && self.lists.lock().unwrap().is_empty()
    }
}

#[async_trait]
impl BatchRouting for FakeBatch {
    async fn fastest_response(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        self.fastest.lock().unwrap().push(data.clone());
        Ok(MessagesOutcome::Message {
            body: data,
            hidden: JsonMap::new(),
        })
    }

    async fn batch_completion(
        &self,
        models: Vec<String>,
        data: JsonMap,
    ) -> Result<BatchAnswers, MessagesCallError> {
        let answers = models
            .iter()
            .map(|model| BatchAnswer::Failed(object(&[("model", text(model))])))
            .collect();
        self.lists.lock().unwrap().push((models, data));
        Ok(BatchAnswers::Single(answers))
    }
}

fn chat_body(model: &str) -> JsonMap {
    let message = object(&[("role", text("user")), ("content", text("hi"))]);
    object(&[
        ("model", text(model)),
        (
            "messages",
            JsonValue::Array(vec![JsonValue::Object(message)]),
        ),
    ])
}

async fn chat_batch(
    data: &JsonMap,
    batch: &FakeBatch,
) -> Result<Option<BatchOutcome>, MessagesCallError> {
    let mock = MockTestingParams { allowed: false };
    call_batch("acompletion", mock, data, Some(batch)).await
}

#[tokio::test]
async fn fastest_response_keeps_the_whole_model() {
    let batch = FakeBatch::default();
    let mut data = chat_body("alpha,beta");
    data.insert("fastest_response".to_owned(), JsonValue::Bool(true));
    data.insert("enable_tag_filtering".to_owned(), JsonValue::Bool(true));
    let outcome = chat_batch(&data, &batch).await.unwrap();
    assert!(matches!(outcome, Some(BatchOutcome::Fastest(_))));
    let sent = batch.fastest.lock().unwrap().clone();
    let [only] = sent.as_slice() else {
        panic!("one fastest call, got {}", sent.len());
    };
    assert_eq!(only.get("model"), Some(&text("alpha,beta")));
    assert!(!only.contains_key("enable_tag_filtering"));
    assert!(batch.lists.lock().unwrap().is_empty());
}

#[rstest]
#[case::spaced_names("alpha, beta", None, &["alpha", "beta"])]
#[case::empty_name_kept("alpha,,beta", None, &["alpha", "", "beta"])]
#[case::fastest_false("alpha,beta", Some(JsonValue::Bool(false)), &["alpha", "beta"])]
#[case::fastest_null("alpha,beta", Some(JsonValue::Null), &["alpha", "beta"])]
#[tokio::test]
async fn the_list_branch_splits_the_model_and_removes_it(
    #[case] model: &str,
    #[case] fastest: Option<JsonValue>,
    #[case] expected: &[&str],
) {
    let batch = FakeBatch::default();
    let mut data = chat_body(model);
    if let Some(flag) = fastest {
        data.insert("fastest_response".to_owned(), flag);
    }
    data.insert("enable_tag_filtering".to_owned(), JsonValue::Bool(true));
    let outcome = chat_batch(&data, &batch).await.unwrap();
    assert!(matches!(
        outcome,
        Some(BatchOutcome::Answers(BatchAnswers::Single(_)))
    ));
    let calls = batch.lists.lock().unwrap().clone();
    let [(models, sent)] = calls.as_slice() else {
        panic!("one list call, got {}", calls.len());
    };
    assert_eq!(models, expected);
    assert!(!sent.contains_key("model"));
    assert!(!sent.contains_key("enable_tag_filtering"));
    assert_eq!(sent.get("messages"), data.get("messages"));
    assert!(batch.fastest.lock().unwrap().is_empty());
}

#[rstest]
#[case::api_key("api_key")]
#[case::api_base("api_base")]
#[tokio::test]
async fn an_api_key_or_base_takes_its_own_branch(#[case] key: &str) {
    let batch = FakeBatch::default();
    let mut data = chat_body("alpha,beta");
    data.insert(key.to_owned(), text("given"));
    let outcome = chat_batch(&data, &batch).await.unwrap();
    assert!(outcome.is_none());
    assert!(batch.untouched());
}

#[rstest]
#[case::another_route_type("anthropic_messages", true)]
#[case::no_router("acompletion", false)]
#[tokio::test]
async fn another_route_type_or_no_router_skips_the_branch(
    #[case] route_type: &str,
    #[case] with_router: bool,
) {
    let batch = FakeBatch::default();
    let port = with_router.then_some::<&dyn BatchRouting>(&batch);
    let mock = MockTestingParams { allowed: false };
    let outcome = call_batch(route_type, mock, &chat_body("alpha,beta"), port)
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert!(batch.untouched());
}

#[rstest]
#[case::no_comma(text("alpha"))]
#[case::not_a_string(JsonValue::Array(vec![text("alpha,beta")]))]
#[case::null(JsonValue::Null)]
#[tokio::test]
async fn a_model_that_is_not_a_comma_string_skips_the_branch(#[case] model: JsonValue) {
    let batch = FakeBatch::default();
    let mut data = chat_body("unused");
    data.insert("model".to_owned(), model);
    let outcome = chat_batch(&data, &batch).await.unwrap();
    assert!(outcome.is_none());
    assert!(batch.untouched());
}

#[tokio::test]
async fn a_body_without_messages_fails_before_the_router_is_called() {
    let batch = FakeBatch::default();
    let data = object(&[("model", text("alpha,beta"))]);
    let Err(error) = chat_batch(&data, &batch).await else {
        panic!("a chat body without messages is refused");
    };
    assert!(matches!(
        &error,
        MessagesCallError::Steps(CallStepError::MissingParam { param, .. }) if param == "messages"
    ));
    assert_eq!(error.status(), 400);
    assert!(batch.untouched());
}

#[tokio::test]
async fn a_mock_param_without_the_opt_in_fails_before_the_router_is_called() {
    let batch = FakeBatch::default();
    let mut data = chat_body("alpha,beta");
    data.insert("mock_timeout".to_owned(), JsonValue::Bool(true));
    let Err(error) = chat_batch(&data, &batch).await else {
        panic!("a gated mock param is refused");
    };
    assert!(matches!(
        &error,
        MessagesCallError::Steps(CallStepError::MockParamsDisabled { names })
            if *names == ["mock_timeout"]
    ));
    assert!(batch.untouched());
}

#[tokio::test]
async fn a_fastest_response_that_is_not_a_bool_answers_a_400_naming_it() {
    let batch = FakeBatch::default();
    let mut data = chat_body("alpha,beta");
    data.insert("fastest_response".to_owned(), text("yes"));
    let Err(error) = chat_batch(&data, &batch).await else {
        panic!("a text fastest_response is refused");
    };
    assert_eq!(error.status(), 400);
    let MessagesCallError::Call(failure) = &error else {
        panic!("the refusal is a call failure");
    };
    assert_eq!(failure.param.as_deref(), Some("fastest_response"));
    assert_eq!(failure.message, "fastest_response must be a boolean");
    assert!(batch.untouched());
}

fn fan_out(names: usize, lists: Option<usize>, fastest: bool) -> JsonMap {
    let model = (0..names)
        .map(|index| format!("m{index}"))
        .collect::<Vec<_>>()
        .join(",");
    let mut data = chat_body(&model);
    if let Some(count) = lists {
        let list = data.get("messages").cloned().unwrap();
        data.insert("messages".to_owned(), JsonValue::Array(vec![list; count]));
    }
    data.insert("fastest_response".to_owned(), JsonValue::Bool(fastest));
    data
}

#[rstest]
#[case::names_at_the_limit(100, None, false)]
#[case::names_times_lists_at_the_limit(2, Some(50), false)]
#[case::fastest_counts_names_only(2, Some(51), true)]
#[case::fastest_names_at_the_limit(100, None, true)]
#[case::an_empty_messages_list_is_one_list(100, Some(0), false)]
#[tokio::test]
async fn a_fan_out_up_to_the_limit_reaches_the_router(
    #[case] names: usize,
    #[case] lists: Option<usize>,
    #[case] fastest: bool,
) {
    let batch = FakeBatch::default();
    let outcome = chat_batch(&fan_out(names, lists, fastest), &batch)
        .await
        .unwrap();
    assert!(outcome.is_some());
    assert!(!batch.untouched());
}

#[rstest]
#[case::names_over_the_limit(101, None, false, 101)]
#[case::names_times_lists_over_the_limit(2, Some(51), false, 102)]
#[case::fastest_names_over_the_limit(101, None, true, 101)]
#[tokio::test]
async fn a_fan_out_over_the_limit_answers_a_400_before_the_router(
    #[case] names: usize,
    #[case] lists: Option<usize>,
    #[case] fastest: bool,
    #[case] calls: usize,
) {
    let batch = FakeBatch::default();
    let Err(error) = chat_batch(&fan_out(names, lists, fastest), &batch).await else {
        panic!("a fan-out over the limit is refused");
    };
    assert_eq!(error.status(), 400);
    let MessagesCallError::Call(failure) = &error else {
        panic!("the refusal is a call failure");
    };
    assert_eq!(failure.param.as_deref(), Some("model"));
    assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(
        failure.message,
        format!("the request asks for {calls} batch calls; the maximum is 100")
    );
    assert!(batch.untouched());
}
