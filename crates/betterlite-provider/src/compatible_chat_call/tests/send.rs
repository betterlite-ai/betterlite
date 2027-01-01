#![cfg(test)]

use std::net::TcpListener as StdListener;
use std::thread;

use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::compatible_line_stream::Mode;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use futures_util::StreamExt as _;
use futures_util::future::join;
use futures_util::stream;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::runtime::Builder;
use tokio::time::timeout;

use super::super::send::CompatibleChatOutcome;
use super::{Call, ChatAnswer, EXCHANGE_TIMEOUT, REPLY, client, finish_chat, logging, plan, serve};

// the exchange completes on a thread that is not the one that built it
#[test]
fn the_execution_completes_on_a_second_thread() {
    let std_listener = StdListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let (mut state, env) = logging(&redactor);
    let mut call = Call::new(Mode::Async);
    call.api_base = Some(format!("http://{addr}/v1"));
    let client = client();
    let execution = call.execution(None, None);
    let future = execution.execute(&client, &mut state, &env);
    let (request, answer) = thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async move {
                    let listener = TcpListener::from_std(std_listener).unwrap();
                    let served = join(serve(&listener, 200, REPLY.as_bytes()), future);
                    timeout(EXCHANGE_TIMEOUT, served).await.unwrap()
                })
            })
            .join()
            .unwrap()
    });
    let CompatibleChatOutcome::Reply(reply) = answer.unwrap() else {
        panic!("a buffered reply");
    };
    assert_eq!(reply.response.model, "openai_like/gpt-4o");
    assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1"));
}

fn assert_masked(state: &LoggingState) {
    let details = serde_json::to_value(&state.model_call_details).unwrap();
    let recorded = &details["additional_args"]["complete_input_dict"];
    assert_eq!(recorded["providers"][0]["api_key"], "sent*****0014");
    assert_eq!(recorded["providers"][0]["name"], "primary");
    assert_eq!(recorded["prompt_cache_key"], "cache-entry");
    if state.request_logging.log_raw_request_response {
        assert_eq!(
            details["raw_request_typed_dict"]["raw_request_body"],
            *recorded
        );
    }
    assert!(!details.to_string().contains("sentinel"));
}

#[rstest]
#[case::same_state(false)]
#[case::fresh_state(true)]
fn raw_request_masks_merged_extra_body_credentials(#[case] fresh: bool) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let (mut state, env) = logging(&redactor);
    state.request_logging.log_raw_request_response = true;
    let mut call = Call::new(Mode::Async);
    call.options = serde_json::from_str(
        r#"{"providers":[],"prompt_cache_key":"cache-entry","extra_body":{"providers":[{"name":"primary","api_key":"sentinel-0014"}]}}"#,
    )
    .unwrap();
    let prepared = plan(&call, &mut state, &env);
    let wire = serde_json::to_value(&prepared.body).unwrap();
    assert_eq!(wire["providers"][0]["api_key"], "sentinel-0014");
    assert_masked(&state);
    let answer = ChatAnswer::Buffered {
        status: 200,
        body: REPLY.as_bytes().to_vec(),
    };
    if fresh {
        state = logging(&redactor).0;
    }
    finish_chat(&prepared, answer, &mut state, &env).unwrap();
    assert_masked(&state);
}

#[test]
fn stream_logs_the_masked_final_body() {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let (mut state, env) = logging(&redactor);
    let mut call = Call::new(Mode::Async);
    call.options = serde_json::from_str(
        r#"{"stream":true,"extra_body":{"stream":false,"providers":[{"api_key":"sentinel-0016"}]}}"#,
    )
    .unwrap();
    let prepared = plan(&call, &mut state, &env);
    let answer = ChatAnswer::Stream {
        body: stream::empty().boxed(),
        limit: 4096,
    };
    finish_chat(&prepared, answer, &mut state, &env).unwrap();
    let details = serde_json::to_value(&state.model_call_details).unwrap();
    let recorded = details["additional_args"]["complete_input_dict"]
        .as_str()
        .unwrap();
    assert!(recorded.contains(r#""api_key": "sent*****0016""#));
    assert!(recorded.contains(r#""stream": true"#));
    assert!(!recorded.contains("sentinel"));
}
