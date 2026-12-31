use rstest::rstest;

use super::support::{Knob, Look, look, run, run_pre};
use crate::logging_pre_post::post_call::{PostCall, post_call};
use crate::logging_pre_post::pre_call::{PreCall, pre_call};

const FUNCTION_TOOL: &str = r#"{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object", "properties": {"token": {"type": "string"}}}}}"#;
const RAW_FLAG: &str = r#","request_logging":{"log_raw_request_response":true}"#;
const METADATA: &str = r#","litellm_params":{"metadata":{"user":"u1"}}"#;

fn call() -> String {
    let mcp_tool = r#"{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bearer sentinel-0001"},"authorization":"sentinel-0002"}"#;
    let server = r#"{"type":"url","url":"https://mcp.example.test/sse","name":"docs","authorization_token":"sentinel-0004"}"#;
    let body = format!(
        r#"{{"model":"gpt-4o","tools":[{mcp_tool},{FUNCTION_TOOL}],"mcp_servers":[{server}],"extra_body":{{"auth_token":"sentinel-0005"}}}}"#
    );
    format!(
        r#"{{"input":"hi","additional_args":{{"api_base":"https://api.example.test/v1","headers":{{}},"complete_input_dict":{body}}}}}"#
    )
}

const MASKED_AUTH_TOKEN: &str = r#""extra_body": {"auth_token": "sent*****0005"}"#;
// the curl text then passes the regex redactor, which takes the whole auth_token pair
const REDACTED_AUTH_TOKEN: &str = r#""extra_body": {"REDACTED"}"#;

#[rstest]
#[case::additional_args("", &[], Look::Detail(&["additional_args", "complete_input_dict"]), MASKED_AUTH_TOKEN)]
#[case::raw_request_body(RAW_FLAG, &[], Look::Detail(&["raw_request_typed_dict", "raw_request_body"]), MASKED_AUTH_TOKEN)]
#[case::metadata_curl(METADATA, &[Knob::GlobalRawLogging], Look::Param("metadata"), REDACTED_AUTH_TOKEN)]
#[case::debug_record("", &[Knob::RequestDebug], Look::Record(0), REDACTED_AUTH_TOKEN)]
fn recorded_body_masks_tool_credentials(
    #[case] extra: &str,
    #[case] knobs: &[Knob],
    #[case] what: Look<'_>,
    #[case] auth_token: &str,
) {
    let run = run_pre(extra, &call(), knobs);
    let shown = look(&run, &what).replace('\\', "");
    let missing: Vec<_> = [
        r#""Authorization": "Bear************0001""#,
        r#""authorization": "sent*****0002""#,
        r#""authorization_token": "sent*****0004""#,
        auth_token,
        r#""server_url": "https://mcp.example.test/sse""#,
        r#""model": "gpt-4o""#,
        FUNCTION_TOOL,
    ]
    .into_iter()
    .filter(|expected| !shown.contains(expected))
    .collect();
    assert_eq!(missing, Vec::<&str>::new(), "{shown}");
    assert!(!shown.contains("sentinel"), "{shown}");
    assert_eq!(look(&run, &Look::Leaks("sentinel")), "clean");
}

#[rstest]
#[case::after_pre_call(true)]
#[case::post_only(false)]
fn buffered_success_keeps_mcp_credentials_masked(#[case] logged_request: bool) {
    let before: PreCall = serde_json::from_str(&call()).unwrap();
    let logged = run("", &[], |state, env| {
        if logged_request {
            pre_call(state, &before, env).unwrap();
        }
        let after = PostCall {
            original_response: serde_json::from_str(r#"{"type":"message","id":"msg-1"}"#).unwrap(),
            input: before.input,
            additional_args: before.additional_args,
        };
        post_call(state, &after, env);
    });
    assert_eq!(
        look(&logged, &Look::Detail(&["log_event_type"])),
        r#""post_api_call""#
    );
    assert!(look(&logged, &Look::Detail(&["original_response"])).contains("msg-1"));
    let body = look(
        &logged,
        &Look::Detail(&["additional_args", "complete_input_dict"]),
    );
    assert!(body.contains(r#""authorization_token": "sent*****0004""#));
    assert_eq!(look(&logged, &Look::Leaks("sentinel")), "clean");
    assert_eq!(
        look(&logged, &Look::Mentions("logger_post:", "sentinel")),
        "no"
    );
}

const PROMOTED_ARGS: &str = r#"{"complete_input_dict":{"model":"gpt-4o","prompt_cache_key":"cache-entry","providers":[{"name":"primary","api_key":"sentinel-0015"}]}}"#;

#[rstest]
#[case::pre_call(true)]
#[case::post_call(false)]
fn promoted_extra_body_is_masked_by_its_logged_name(#[case] before_send: bool) {
    let logged = run("", &[], |state, env| {
        state.optional_params = serde_json::from_str(
            r#"{"extra_body":{"providers":[{"name":"primary","api_key":"sent*****0015"}]}}"#,
        )
        .unwrap();
        if before_send {
            let request = format!(r#"{{"input":"hi","additional_args":{PROMOTED_ARGS}}}"#);
            pre_call(state, &serde_json::from_str(&request).unwrap(), env).unwrap();
        } else {
            let reply = format!(
                r#"{{"original_response":"ok","input":"hi","additional_args":{PROMOTED_ARGS}}}"#
            );
            post_call(state, &serde_json::from_str(&reply).unwrap(), env);
        }
    });
    let body = look(
        &logged,
        &Look::Detail(&["additional_args", "complete_input_dict"]),
    );
    assert!(body.contains(r#""api_key": "sent*****0015""#), "{body}");
    assert!(
        body.contains(r#""prompt_cache_key": "cache-entry""#),
        "{body}"
    );
    assert_eq!(look(&logged, &Look::Leaks("sentinel")), "clean");
}

#[test]
fn extra_body_integer_past_u64_stays_in_the_recorded_body() {
    let body = r#"{"model":"gpt-4o","extra_body":{"trace_id":18446744073709551616,"auth_token":"sentinel-0006"}}"#;
    let call = format!(
        r#"{{"input":"hi","additional_args":{{"api_base":"https://api.example.test/v1","headers":{{}},"complete_input_dict":{body}}}}}"#
    );
    let run = run_pre("", &call, &[]);
    let shown = look(
        &run,
        &Look::Detail(&["additional_args", "complete_input_dict"]),
    );
    assert!(
        shown.contains(r#""trace_id": 18446744073709551616"#),
        "{shown}"
    );
    assert!(
        shown.contains(r#""auth_token": "sent*****0006""#),
        "{shown}"
    );
}
