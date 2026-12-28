use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use betterlite_bedrock::bedrock_settings::{BedrockError, ErrorHeaders, ErrorInput, HeaderError};
use betterlite_bedrock::count_call::handler::{
    CountTokensHandler, CountTokensHandlerError, CountTokensHandlerRequest,
};
use betterlite_bedrock::count_call::reply::CountResponse;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;

use super::super::tokens::CountTokensAdapter;
use crate::bedrock_llm_route::{CountTokensBackend as _, CountTokensFailure};

const HAIKU_BODY: &str =
    r#"{"model":"anthropic.claude-3-haiku","messages":[{"role":"user","content":"hi"}]}"#;

const COUNT_REPLY: &str = r#"{"input_tokens":12}"#;

#[derive(Debug, PartialEq)]
struct Recorded {
    request_data: IndexMap<String, Json>,
    litellm_params: BTreeMap<String, String>,
    resolved_model: String,
}

enum Answer {
    Reply(Option<CountResponse>),
    Record {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Header,
}

struct RecordingHandler {
    answer: Answer,
    calls: Mutex<Vec<Recorded>>,
}

impl CountTokensHandler for RecordingHandler {
    fn handle_count_tokens_request(
        &self,
        request: &CountTokensHandlerRequest<'_>,
        _now: SystemTime,
    ) -> impl Future<Output = Result<Option<CountResponse>, CountTokensHandlerError>> + Send {
        let litellm_params = request
            .litellm_params
            .iter()
            .map(|(name, raw)| (name.clone(), raw.get().to_owned()))
            .collect();
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Recorded {
                request_data: request.request_data.clone(),
                litellm_params,
                resolved_model: request.resolved_model.to_owned(),
            });
        ready(match &self.answer {
            Answer::Reply(reply) => Ok(reply.clone()),
            Answer::Record { status, headers } => {
                let error = BedrockError::try_from(ErrorInput {
                    status_code: *status,
                    message: "Too many requests".to_owned(),
                    request: None,
                    body: None,
                    status_code_is_synthesized: false,
                    headers: Some(ErrorHeaders::Http(headers.clone())),
                    response: None,
                })
                .unwrap();
                Err(CountTokensHandlerError::Record {
                    status: *status,
                    error: Box::new(error),
                })
            }
            Answer::Header => Err(CountTokensHandlerError::Header(HeaderError::NotAscii {
                name: "x-trace".to_owned(),
            })),
        })
    }
}

fn adapter(answer: Answer) -> CountTokensAdapter<RecordingHandler> {
    CountTokensAdapter {
        handler: RecordingHandler {
            answer,
            calls: Mutex::new(Vec::new()),
        },
    }
}

fn body() -> JsonObject {
    serde_json::from_str(HAIKU_BODY).unwrap()
}

fn params() -> IndexMap<String, JsonValue> {
    IndexMap::from([
        ("aws_region_name".to_owned(), json!("us-east-1")),
        ("max_retries".to_owned(), json!(2)),
    ])
}

async fn count(answer: Answer) -> Result<JsonValue, CountTokensFailure> {
    adapter(answer)
        .handle_count_tokens_request(&body(), &params(), "anthropic.claude-3-haiku")
        .await
}

#[tokio::test]
async fn tokens_reach_the_handler_and_the_count_comes_back() {
    let reply: CountResponse = serde_json::from_str(COUNT_REPLY).unwrap();
    let counter = adapter(Answer::Reply(Some(reply)));

    let answer = counter
        .handle_count_tokens_request(&body(), &params(), "anthropic.claude-3-haiku")
        .await;

    let expected: JsonValue = serde_json::from_str(COUNT_REPLY).unwrap();
    assert_eq!(answer, Ok(expected));
    let calls = counter
        .handler
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        *calls,
        vec![Recorded {
            request_data: serde_json::from_str(HAIKU_BODY).unwrap(),
            litellm_params: BTreeMap::from([
                ("aws_region_name".to_owned(), "\"us-east-1\"".to_owned()),
                ("max_retries".to_owned(), "2".to_owned()),
            ]),
            resolved_model: "anthropic.claude-3-haiku".to_owned(),
        }]
    );
}

#[tokio::test]
async fn tokens_answer_null_when_the_handler_answers_none() {
    assert_eq!(count(Answer::Reply(None)).await, Ok(JsonValue::Null));
}

#[rstest]
#[case::upstream_headers(
    vec![("retry-after", "3"), ("x-amzn-requestid", "req-1")],
    Some(vec![("retry-after", "3"), ("x-amzn-requestid", "req-1")])
)]
#[case::repeated_header_joins(
    vec![("x-amzn-trace", "a"), ("x-amzn-trace", "b")],
    Some(vec![("x-amzn-trace", "a, b")])
)]
#[case::no_headers(vec![], None)]
#[tokio::test]
async fn tokens_bedrock_failure_keeps_status_message_and_headers(
    #[case] upstream: Vec<(&str, &str)>,
    #[case] expected: Option<Vec<(&str, &str)>>,
) {
    let headers = upstream
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();

    let failure = count(Answer::Record {
        status: 429,
        headers,
    })
    .await;

    let response_headers = expected.map(|pairs| {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    });
    assert_eq!(
        failure,
        Err(CountTokensFailure::Bedrock {
            status: 429,
            message: "Too many requests".to_owned(),
            response_headers,
        })
    );
}

#[tokio::test]
async fn tokens_other_handler_error_keeps_its_text() {
    assert_eq!(
        count(Answer::Header).await,
        Err(CountTokensFailure::Other(
            "header x-trace cannot be encoded as ASCII".to_owned()
        ))
    );
}
