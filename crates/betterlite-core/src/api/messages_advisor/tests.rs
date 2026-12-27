#![cfg(test)]
#![expect(
    clippy::too_many_lines,
    reason = "each behavior test walks one whole advisor loop and checks every call it made"
)]

use std::iter::repeat_with;
use std::net::IpAddr;
use std::sync::Arc;

use betterlite_config::tls::Verification;
use betterlite_http::user_url::error::SsrfError;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use self::support::{
    Answer, Fixture, Harness, advisor_tool, advisor_tool_with, custom_tool, field, handler,
    json_value, object, question_input, raise_class, regular_tool, response, settings, text_block,
    tool_loop_answers, tool_use, tool_use_named,
};
use super::credentials::{AdvisorUrlValidation as _, validate_api_base};
use super::settings::{AdvisorFlag, AdvisorSettings};
use super::tool::ADVISOR_TOOL_DESCRIPTION;
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::messages_native_execute::error::MessagesExecuteError;
use crate::api::messages_native_execute::seams::{ADVISOR_TOOL_TYPE, MessagesInterceptor as _};

mod config;
mod support;
mod wiring;

#[tokio::test]
async fn advisor_tool_loop() {
    let mut fixture = Fixture::new(Some(vec![
        advisor_tool("advisor-1", None),
        regular_tool(),
        custom_tool(),
    ]));
    fixture.metadata = Some(object(vec![("team", Json::Text("t1".to_owned()))]));
    fixture.kwargs.insert(
        "litellm_call_id".to_owned(),
        Json::Text("call-42".to_owned()),
    );
    fixture
        .kwargs
        .insert("user".to_owned(), Json::Text("alice".to_owned()));
    let (executor, advisor, last) = tool_loop_answers();
    let harness = Arc::new(Harness::with_answers(executor, advisor));
    let advisor_handler = handler(&harness, settings(false));

    let result = advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();
    let MessagesEntryResult::Response(answer) = result else {
        panic!("a non-streaming request answers with the final response")
    };
    assert_eq!(answer, last);

    let calls = harness.calls();
    assert_eq!(calls.len(), 3);
    let first = &calls[0];
    assert_eq!(first.role, "executor");
    assert_eq!(first.model, "executor-1");
    assert!(!first.stream);
    assert_eq!(first.max_tokens, 1024);
    assert_eq!(
        first.metadata_field("advisor_sub_call"),
        Some(&Json::Bool(false))
    );
    assert_eq!(
        first.metadata_field("parent_request_id"),
        Some(&Json::Text("call-42".to_owned()))
    );
    assert_eq!(
        first.metadata_field("team"),
        Some(&Json::Text("t1".to_owned()))
    );
    assert_eq!(
        first.kwargs.get("user"),
        Some(&Json::Text("alice".to_owned()))
    );
    assert!(!first.kwargs.contains_key("litellm_call_id"));
    let tools = first.tools.as_ref().expect("the executor keeps its tools");
    assert_eq!(tools.len(), 3);
    assert_eq!(
        field(&tools[0], "name"),
        Some(&Json::Text("advisor".to_owned()))
    );
    assert_eq!(
        field(&tools[0], "description"),
        Some(&Json::Text(ADVISOR_TOOL_DESCRIPTION.to_owned()))
    );
    let schema = field(&tools[0], "input_schema").expect("the synthetic tool has a schema");
    assert_eq!(
        field(schema, "required"),
        Some(&Json::List(vec![Json::Text("question".to_owned())]))
    );
    assert_eq!(tools[1], regular_tool());
    assert_eq!(tools[2], custom_tool());

    let second = &calls[1];
    assert_eq!(second.role, "advisor");
    assert_eq!(second.model, "advisor-1");
    assert_eq!(second.tools, None);
    assert_eq!(second.custom_llm_provider, None);
    assert_eq!(second.api_key, None);
    assert_eq!(second.api_base, None);
    assert_eq!(second.kwargs, IndexMap::new());
    assert_eq!(
        second.metadata_field("advisor_sub_call"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        second.metadata_field("parent_request_id"),
        Some(&Json::Text("call-42".to_owned()))
    );
    assert_eq!(
        second.messages,
        vec![
            json_value(r#"{"role":"user","content":"hi"}"#),
            object(vec![
                ("role", Json::Text("assistant".to_owned())),
                ("content", Json::List(vec![text_block("Let me ask.")])),
            ]),
            json_value(r#"{"role":"user","content":"How?"}"#),
        ]
    );

    let third = &calls[2];
    assert_eq!(third.role, "executor");
    let injected = object(vec![
        ("role", Json::Text("assistant".to_owned())),
        (
            "content",
            Json::List(vec![
                text_block("Let me ask."),
                tool_use("tu-1", Some(question_input("How?"))),
            ]),
        ),
    ]);
    let tool_result = object(vec![
        ("role", Json::Text("user".to_owned())),
        (
            "content",
            Json::List(vec![object(vec![
                ("type", Json::Text("tool_result".to_owned())),
                ("tool_use_id", Json::Text("tu-1".to_owned())),
                ("content", Json::Text("Do X.\nThen Y.".to_owned())),
            ])]),
        ),
    ]);
    assert_eq!(
        third.messages,
        vec![
            json_value(r#"{"role":"user","content":"hi"}"#),
            injected,
            tool_result,
        ]
    );
}

// The executor's own options ride only the executor turn; both advisor paths drop them.
#[rstest]
#[case::direct(false)]
#[case::routed(true)]
#[tokio::test]
async fn executor_options_stay_off_the_advisor_call(#[case] serves: bool) {
    let mut fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    fixture.stop_sequences = Some(json_value(r#"["STOP"]"#));
    fixture.system = Some(json_value(r#"{"type":"text","text":"sys"}"#));
    fixture.temperature = Some(json_value("0.2"));
    fixture.thinking = Some(json_value(r#"{"type":"enabled","budget_tokens":1024}"#));
    fixture.tool_choice = Some(json_value(r#"{"type":"any"}"#));
    fixture.top_k = Some(json_value("5"));
    fixture.top_p = Some(json_value("0.9"));
    let (executor, advisor, _last) = tool_loop_answers();
    let harness = Arc::new(Harness::with_answers(executor, advisor).with_serves(serves));
    let advisor_handler = handler(&harness, settings(false));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[1].role,
        if serves { "advisor_routed" } else { "advisor" }
    );
    assert_eq!(calls[0].stop_sequences, fixture.stop_sequences);
    assert_eq!(calls[0].system, fixture.system);
    assert_eq!(calls[0].temperature, fixture.temperature);
    assert_eq!(calls[0].thinking, fixture.thinking);
    assert_eq!(calls[0].tool_choice, fixture.tool_choice);
    assert_eq!(calls[0].top_k, fixture.top_k);
    assert_eq!(calls[0].top_p, fixture.top_p);
    assert_eq!(calls[2].stop_sequences, fixture.stop_sequences);
    assert_eq!(calls[2].system, fixture.system);
    assert_eq!(calls[2].temperature, fixture.temperature);
    assert_eq!(calls[2].thinking, fixture.thinking);
    assert_eq!(calls[2].tool_choice, fixture.tool_choice);
    assert_eq!(calls[2].top_k, fixture.top_k);
    assert_eq!(calls[2].top_p, fixture.top_p);
    assert_eq!(calls[1].stop_sequences, None);
    assert_eq!(calls[1].system, None);
    assert_eq!(calls[1].temperature, None);
    assert_eq!(calls[1].thinking, None);
    assert_eq!(calls[1].tool_choice, None);
    assert_eq!(calls[1].top_k, None);
    assert_eq!(calls[1].top_p, None);
}

#[tokio::test]
async fn advisor_use_blocks_need_the_tool_use_type_and_the_advisor_name() {
    let first = response(vec![
        object(vec![
            ("type", Json::Text("text".to_owned())),
            ("text", Json::Text("not a tool use".to_owned())),
            ("name", Json::Text("advisor".to_owned())),
        ]),
        tool_use_named("tu-other", "other", None),
        tool_use("tu-1", Some(question_input("How?"))),
    ]);
    let last = response(vec![text_block("Done.")]);
    let executor = vec![Answer::Response(first), Answer::Response(last)];
    let advisor = vec![Answer::Response(response(vec![text_block("Do X.")]))];
    let fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    let harness = Arc::new(Harness::with_answers(executor, advisor));
    let advisor_handler = handler(&harness, settings(false));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    assert_eq!(calls.len(), 3);
    let asked = calls[1].messages.last().expect("the question turn");
    assert_eq!(
        field(asked, "content"),
        Some(&Json::Text("How?".to_owned()))
    );
    let result_turn = calls[2].messages.last().expect("the tool_result turn");
    let Some(Json::List(results)) = field(result_turn, "content") else {
        panic!("the tool_result turn carries a content list")
    };
    assert_eq!(
        field(&results[0], "tool_use_id"),
        Some(&Json::Text("tu-1".to_owned()))
    );
}

#[rstest]
#[case::default_five(None, 5_i64)]
#[case::explicit_one(Some(1_i64), 1_i64)]
#[case::explicit_zero(Some(0_i64), 0_i64)]
#[case::explicit_negative(Some(-1_i64), -1_i64)]
#[tokio::test]
async fn advisor_max_uses(#[case] max_uses: Option<i64>, #[case] allowed: i64) {
    let fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", max_uses)]));
    let executor_calls = usize::try_from(allowed.max(0)).unwrap().saturating_add(1);
    let advisor_calls = usize::try_from(allowed.max(0)).unwrap();
    let executor = repeat_with(|| Answer::Response(response(vec![tool_use("tu-loop", None)])))
        .take(executor_calls)
        .collect();
    let advisor = repeat_with(|| Answer::Response(response(vec![text_block("advice")])))
        .take(advisor_calls)
        .collect();
    let harness = Arc::new(Harness::with_answers(executor, advisor));
    let advisor_handler = handler(&harness, settings(false));

    let Err(error) = advisor_handler.handle(&fixture.interceptor_request()).await else {
        panic!("a request that never stops asking the advisor must fail")
    };
    let (class, message) = raise_class(error);
    assert_eq!(class, "AdvisorMaxIterationsError");
    assert_eq!(
        message,
        format!(
            "Advisor orchestration loop exceeded max_uses={allowed}. Increase max_uses in the \
             advisor tool definition or cap the request."
        )
    );
    let calls = harness.calls();
    assert_eq!(
        calls.iter().filter(|call| call.role == "executor").count(),
        executor_calls
    );
    assert_eq!(
        calls.iter().filter(|call| call.role == "advisor").count(),
        advisor_calls
    );
}

#[rstest]
#[case::router_unknown(false, "advisor")]
#[case::router_serves(true, "advisor_routed")]
#[tokio::test]
async fn caller_credentials_disabled(#[case] serves: bool, #[case] role: &'static str) {
    let tool = advisor_tool_with(
        "advisor-1",
        None,
        vec![
            ("api_key", Json::Text("caller-key".to_owned())),
            ("api_base", Json::Text("https://caller.example".to_owned())),
        ],
    );
    let mut fixture = Fixture::new(Some(vec![tool]));
    fixture.kwargs.insert(
        "litellm_call_id".to_owned(),
        Json::Text("call-7".to_owned()),
    );
    let (executor, advisor, _last) = tool_loop_answers();
    let harness = Arc::new(Harness::with_answers(executor, advisor).with_serves(serves));
    let advisor_handler = handler(&harness, settings(false));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    assert_eq!(calls.len(), 3);
    let advisor_call = &calls[1];
    assert_eq!(advisor_call.role, role);
    assert_eq!(advisor_call.api_key, None);
    assert_eq!(advisor_call.api_base, None);
    assert_eq!(advisor_call.custom_llm_provider, None);
    assert!(harness.validated().is_empty());
    assert_eq!(calls[0].api_key, None);
    assert_eq!(calls[0].api_base, None);
    assert_eq!(calls[2].api_key, None);
    assert_eq!(calls[2].api_base, None);
}

// A bool in the credential case table; the newtype keeps struct_excessive_bools off it.
#[derive(Clone, Copy)]
struct Flag(bool);

struct CredentialCase {
    tool_api_key: Option<&'static str>,
    tool_api_base: Option<&'static str>,
    user_url_validation: bool,
    tls_verification_disabled: bool,
    serves: Flag,
    validation_error: Option<SsrfError>,
    expected: CredentialExpected,
}

enum CredentialExpected {
    Direct {
        api_key: Option<&'static str>,
        api_base: Option<&'static str>,
    },
    Rejected {
        class: &'static str,
        message: &'static str,
    },
}

const WITHOUT_KEY: &str = "advisor tool definition sets 'api_base' without 'api_key'. A \
                           caller-supplied api_base is only honored alongside a caller-supplied \
                           api_key, so the proxy's own credentials are never sent to a \
                           caller-chosen destination.";
const TLS_DISABLED: &str = "advisor tool definition sets 'api_base' but the proxy has TLS \
                            verification disabled (litellm.ssl_verify=False), so a caller-supplied \
                            api_base can't be safely validated against DNS rebinding.";
const HTTP_BASE: &str = "advisor tool definition sets 'api_base'='http://advisor.example', which \
                         must use the https scheme.";

fn blocked_address() -> SsrfError {
    SsrfError::BlockedAddress {
        address: IpAddr::from([127, 0, 0, 1]),
    }
}

#[rstest]
#[case::key_and_base(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: Some("https://advisor.example"),
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(false),
    validation_error: None,
    expected: CredentialExpected::Direct {
        api_key: Some("deploy-key"),
        api_base: Some("https://advisor.example"),
    },
})]
#[case::key_without_base(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: None,
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(false),
    validation_error: None,
    expected: CredentialExpected::Direct {
        api_key: Some("deploy-key"),
        api_base: None,
    },
})]
#[case::key_without_base_router_serves(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: None,
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(true),
    validation_error: None,
    expected: CredentialExpected::Direct {
        api_key: Some("deploy-key"),
        api_base: None,
    },
})]
#[case::router_serves_but_credentials_win(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: Some("https://advisor.example"),
    user_url_validation: false,
    tls_verification_disabled: false,
    serves: Flag(true),
    validation_error: None,
    expected: CredentialExpected::Direct {
        api_key: Some("deploy-key"),
        api_base: Some("https://advisor.example"),
    },
})]
#[case::base_without_key(CredentialCase {
    tool_api_key: None,
    tool_api_base: Some("https://advisor.example"),
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(false),
    validation_error: None,
    expected: CredentialExpected::Rejected {
        class: "ValueError",
        message: WITHOUT_KEY,
    },
})]
#[case::empty_key_with_base(CredentialCase {
    tool_api_key: Some(""),
    tool_api_base: Some("https://advisor.example"),
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(false),
    validation_error: None,
    expected: CredentialExpected::Rejected {
        class: "ValueError",
        message: WITHOUT_KEY,
    },
})]
#[case::http_base(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: Some("http://advisor.example"),
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(false),
    validation_error: None,
    expected: CredentialExpected::Rejected {
        class: "ValueError",
        message: HTTP_BASE,
    },
})]
#[case::tls_verification_disabled(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: Some("https://advisor.example"),
    user_url_validation: true,
    tls_verification_disabled: true,
    serves: Flag(false),
    validation_error: None,
    expected: CredentialExpected::Rejected {
        class: "ValueError",
        message: TLS_DISABLED,
    },
})]
#[case::blocked_base(CredentialCase {
    tool_api_key: Some("deploy-key"),
    tool_api_base: Some("https://127.0.0.1"),
    user_url_validation: true,
    tls_verification_disabled: false,
    serves: Flag(false),
    validation_error: Some(blocked_address()),
    expected: CredentialExpected::Rejected {
        class: "SSRFError",
        message: "URL targets a blocked address (127.0.0.1). If this is a legitimate internal \
                  service, add the host to `user_url_allowed_hosts` in litellm_settings.",
    },
})]
#[tokio::test]
async fn advisor_deployment_credentials(#[case] case: CredentialCase) {
    let mut extra = Vec::new();
    if let Some(api_key) = case.tool_api_key {
        extra.push(("api_key", Json::Text(api_key.to_owned())));
    }
    if let Some(api_base) = case.tool_api_base {
        extra.push(("api_base", Json::Text(api_base.to_owned())));
    }
    let tool = advisor_tool_with("advisor-1", None, extra);
    let fixture = Fixture::new(Some(vec![tool]));
    let (executor, advisor, _last) = tool_loop_answers();
    let mut harness = Harness::with_answers(executor, advisor).with_serves(case.serves.0);
    if let Some(error) = case.validation_error {
        harness = harness.with_validation_error(error);
    }
    let settings = AdvisorSettings {
        allow_client_side_credentials: true,
        tls_verification_disabled: AdvisorFlag(case.tls_verification_disabled),
        user_url_validation: case.user_url_validation,
    };
    let shared = Arc::new(harness);
    let advisor_handler = handler(&shared, settings);

    let result = advisor_handler.handle(&fixture.interceptor_request()).await;
    match case.expected {
        CredentialExpected::Direct { api_key, api_base } => {
            result.unwrap();
            let calls = shared.calls();
            assert_eq!(calls[1].role, "advisor");
            assert_eq!(calls[1].api_key.as_deref(), api_key);
            assert_eq!(calls[1].api_base.as_deref(), api_base);
            let validated = shared.validated();
            if case.user_url_validation && api_base.is_some() {
                assert_eq!(validated, vec![api_base.unwrap().to_owned()]);
            } else {
                assert!(validated.is_empty(), "{validated:?}");
            }
            assert!(calls[0].api_key.is_none());
            assert!(calls[0].api_base.is_none());
        }
        CredentialExpected::Rejected { class, message } => {
            let Err(error) = result else {
                panic!("credentials the proxy refuses must fail the request")
            };
            let (raised_class, raised_message) = raise_class(error);
            assert_eq!(raised_class, class);
            assert_eq!(raised_message, message);
            assert!(shared.calls().is_empty());
        }
    }
}

// "", like None, leaves the advisor call to the router: supplied() is False in advisor.py.
#[tokio::test]
async fn an_empty_credential_leaves_the_advisor_call_to_the_router() {
    let tool = advisor_tool_with(
        "advisor-1",
        None,
        vec![("api_key", Json::Text(String::new()))],
    );
    let fixture = Fixture::new(Some(vec![tool]));
    let (executor, advisor, _last) = tool_loop_answers();
    let harness = Arc::new(Harness::with_answers(executor, advisor).with_serves(true));
    let advisor_handler = handler(&harness, settings(true));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    assert_eq!(calls[1].role, "advisor_routed");
    assert_eq!(calls[1].api_key, None);
}

#[tokio::test]
async fn real_url_validator_refuses_a_blocked_address() {
    let validator = UrlValidator::new(SystemResolver, &[], &Verification::Enabled);
    let error = validator.check("https://127.0.0.1").await.unwrap_err();
    assert!(error.to_string().contains("blocked address"), "{error}");
}

#[tokio::test]
async fn fixed_advisor_validator_uses_the_settings_switch() {
    let validator = UrlValidator::new(SystemResolver, &[], &Verification::Enabled);
    let mut policy = settings(true);
    let base = "https://127.0.0.1";
    let error = validate_api_base(base, &policy, &validator)
        .await
        .unwrap_err();
    assert_eq!(raise_class(error).0, "SSRFError");
    policy.user_url_validation = false;
    validate_api_base(base, &policy, &validator).await.unwrap();
}

#[rstest]
#[case::default_question(None, "Please provide guidance on the current task.")]
#[case::caller_question(Some("How do I proceed?"), "How do I proceed?")]
#[tokio::test]
async fn advisor_context_injection(
    #[case] question: Option<&str>,
    #[case] expected_question: &str,
) {
    let system_row = json_value(r#"{"role":"system","content":"system prompt"}"#);
    let hello = json_value(r#"{"role":"user","content":"hello"}"#);
    let next = json_value(r#"{"role":"user","content":"next"}"#);
    let old_use = object(vec![
        ("type", Json::Text("server_tool_use".to_owned())),
        ("name", Json::Text("advisor".to_owned())),
        ("id", Json::Text("old-1".to_owned())),
    ]);
    let old_result = object(vec![
        ("type", Json::Text("advisor_tool_result".to_owned())),
        ("tool_use_id", Json::Text("old-1".to_owned())),
        ("content", Json::List(vec![text_block("Old advice")])),
    ]);
    let kept_text = object(vec![
        ("type", Json::Text("text".to_owned())),
        ("text", Json::Text("kept".to_owned())),
        (
            "provider_specific_fields",
            object(vec![("span", Json::Text("s1".to_owned()))]),
        ),
    ]);
    let history = object(vec![
        ("role", Json::Text("assistant".to_owned())),
        (
            "content",
            Json::List(vec![old_use, old_result, kept_text.clone()]),
        ),
    ]);
    let executor_text = object(vec![
        ("type", Json::Text("text".to_owned())),
        ("text", Json::Text("Thinking.".to_owned())),
        (
            "provider_specific_fields",
            object(vec![("span", Json::Text("x".to_owned()))]),
        ),
    ]);
    let executor_use = tool_use("tu-9", question.map(question_input));
    let first_executor = response(vec![executor_text.clone(), executor_use.clone()]);
    let last = response(vec![text_block("done")]);
    let advisor = response(vec![
        text_block("Fresh"),
        object(vec![
            ("type", Json::Text("tool_use".to_owned())),
            ("text", Json::Text("not advice".to_owned())),
        ]),
    ]);
    let executor = vec![
        Answer::Response(first_executor),
        Answer::Response(last.clone()),
    ];

    let mut fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    fixture.messages = vec![
        system_row.clone(),
        hello.clone(),
        history.clone(),
        next.clone(),
    ];
    let harness = Arc::new(Harness::with_answers(
        executor,
        vec![Answer::Response(advisor)],
    ));
    let advisor_handler = handler(&harness, settings(false));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    let stripped = object(vec![
        ("role", Json::Text("assistant".to_owned())),
        (
            "content",
            Json::List(vec![
                text_block("<advisor_feedback>\nOld advice\n</advisor_feedback>"),
                kept_text,
            ]),
        ),
    ]);
    assert_eq!(
        calls[1].messages,
        vec![
            hello.clone(),
            stripped.clone(),
            next.clone(),
            object(vec![
                ("role", Json::Text("assistant".to_owned())),
                ("content", Json::List(vec![text_block("Thinking.")])),
            ]),
            object(vec![
                ("role", Json::Text("user".to_owned())),
                ("content", Json::Text(expected_question.to_owned())),
            ]),
        ]
    );
    let injected = object(vec![
        ("role", Json::Text("assistant".to_owned())),
        ("content", Json::List(vec![executor_text, executor_use])),
    ]);
    let tool_result = object(vec![
        ("role", Json::Text("user".to_owned())),
        (
            "content",
            Json::List(vec![object(vec![
                ("type", Json::Text("tool_result".to_owned())),
                ("tool_use_id", Json::Text("tu-9".to_owned())),
                ("content", Json::Text("Fresh".to_owned())),
            ])]),
        ),
    ]);
    assert_eq!(
        calls[2].messages,
        vec![system_row, hello, stripped, next, injected, tool_result]
    );
}

#[tokio::test]
async fn unmodeled_block_and_input_fields_survive_the_turn() {
    let cited = object(vec![
        ("type", Json::Text("text".to_owned())),
        ("text", Json::Text("Let me ask.".to_owned())),
        ("citations", json_value(r#"[{"start":0}]"#)),
        ("cache_control", Json::Null),
    ]);
    let looked_up = tool_use_named("tu-0", "lookup", Some(json_value(r#"{"question":null}"#)));
    let asked = tool_use("tu-1", Some(json_value(r#"{"question":"How?","depth":2}"#)));
    let first = response(vec![cited.clone(), looked_up.clone(), asked.clone()]);
    let last = response(vec![text_block("Done.")]);
    let executor = vec![Answer::Response(first), Answer::Response(last)];
    let advisor = vec![Answer::Response(response(vec![text_block("Do X.")]))];
    let fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    let harness = Arc::new(Harness::with_answers(executor, advisor));
    let advisor_handler = handler(&harness, settings(false));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    let context = field(&calls[1].messages[1], "content").expect("the advisor context turn");
    assert_eq!(context, &Json::List(vec![cited.clone()]));
    let question = field(&calls[1].messages[2], "content").expect("the question turn");
    assert_eq!(question, &Json::Text("How?".to_owned()));
    let injected = field(&calls[2].messages[1], "content").expect("the injected assistant turn");
    assert_eq!(injected, &Json::List(vec![cited, looked_up, asked]));
}

#[tokio::test]
async fn a_null_advisor_question_takes_the_default() {
    let first = response(vec![tool_use(
        "tu-1",
        Some(object(vec![("question", Json::Null)])),
    )]);
    let last = response(vec![text_block("Done.")]);
    let executor = vec![Answer::Response(first), Answer::Response(last)];
    let advisor = vec![Answer::Response(response(vec![text_block("Do X.")]))];
    let fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    let harness = Arc::new(Harness::with_answers(executor, advisor));
    let advisor_handler = handler(&harness, settings(false));

    advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();

    let calls = harness.calls();
    let question = field(
        calls[1].messages.last().expect("the question turn"),
        "content",
    )
    .expect("the question turn");
    assert_eq!(
        question,
        &Json::Text("Please provide guidance on the current task.".to_owned())
    );
}

#[rstest]
#[case::input_not_an_object(r#""not a map""#, "input", "an object")]
#[case::question_not_a_string(r#"{"question":5}"#, "input.question", "a string")]
#[tokio::test]
async fn a_wrong_typed_advisor_input_names_the_field(
    #[case] raw: &'static str,
    #[case] named: &'static str,
    #[case] expected: &'static str,
) {
    let first = response(vec![tool_use("tu-1", Some(json_value(raw)))]);
    let fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    let harness = Arc::new(Harness::with_answers(
        vec![Answer::Response(first)],
        Vec::new(),
    ));
    let advisor_handler = handler(&harness, settings(false));

    let Err(error) = advisor_handler.handle(&fixture.interceptor_request()).await else {
        panic!("an advisor tool_use with a wrong-typed input must be refused")
    };
    match error {
        MessagesExecuteError::FieldType {
            field: named_field,
            expected: named_expected,
        } => {
            assert_eq!(named_field, named);
            assert_eq!(named_expected, expected);
        }
        other @ (MessagesExecuteError::Transform(_)
        | MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::Raised(_)
        | MessagesExecuteError::Classified(_)) => {
            panic!("a wrong-typed advisor input raises a field error, not {other}")
        }
    }
}

#[tokio::test]
async fn handle_wraps_the_final_response_as_a_fake_stream() {
    let mut fixture = Fixture::new(Some(vec![advisor_tool("advisor-1", None)]));
    fixture.stream = true;
    let (executor, advisor, _last) = tool_loop_answers();
    let harness = Arc::new(Harness::with_answers(executor, advisor));
    let advisor_handler = handler(&harness, settings(false));

    let result = advisor_handler
        .handle(&fixture.interceptor_request())
        .await
        .unwrap();
    let MessagesEntryResult::Stream(mut stream) = result else {
        panic!("a streaming request answers with the fake SSE stream")
    };
    let frame = stream.next_chunk().await.unwrap().expect("a first chunk");
    let frame_text = String::from_utf8(frame).unwrap();
    assert!(
        frame_text.starts_with("event: message_start"),
        "{frame_text}"
    );
}

#[test]
fn can_handle_matches_advisor_requests() {
    let harness = Arc::new(Harness::with_answers(Vec::new(), Vec::new()));
    let advisor_handler = handler(&harness, settings(false));
    let advisor = vec![advisor_tool("advisor-1", None)];
    assert!(advisor_handler.can_handle(Some(&advisor), Some("openai")));
    assert!(advisor_handler.can_handle(Some(&advisor), None));
    assert!(!advisor_handler.can_handle(Some(&advisor), Some("anthropic")));
    assert!(!advisor_handler.can_handle(None, Some("openai")));
    assert!(!advisor_handler.can_handle(Some(&[]), Some("openai")));
    assert!(!advisor_handler.can_handle(Some(&[regular_tool()]), Some("openai")));
}

#[tokio::test]
async fn missing_tool_and_missing_model_raise_the_litellm_value_errors() {
    let harness = Arc::new(Harness::with_answers(Vec::new(), Vec::new()));
    let advisor_handler = handler(&harness, settings(false));
    let without_advisor = Fixture::new(Some(vec![regular_tool()]));
    let Err(no_tool_error) = advisor_handler
        .handle(&without_advisor.interceptor_request())
        .await
    else {
        panic!("handle() refuses a request without an advisor tool")
    };
    let (no_tool_class, no_tool_message) = raise_class(no_tool_error);
    assert_eq!(no_tool_class, "ValueError");
    assert_eq!(
        no_tool_message,
        "handle() called but no advisor_20260301 tool found in tools list"
    );

    let missing_model = Fixture::new(Some(vec![object(vec![(
        "type",
        Json::Text(ADVISOR_TOOL_TYPE.to_owned()),
    )])]));
    let Err(missing_model_error) = advisor_handler
        .handle(&missing_model.interceptor_request())
        .await
    else {
        panic!("the advisor tool must name its model")
    };
    let (missing_model_class, missing_model_message) = raise_class(missing_model_error);
    assert_eq!(missing_model_class, "ValueError");
    assert_eq!(
        missing_model_message,
        "advisor tool definition must include a 'model' field specifying the advisor model"
    );

    let typed_without_advisor = Fixture::new(Some(vec![custom_tool()]));
    let Err(custom_tool_error) = advisor_handler
        .handle(&typed_without_advisor.interceptor_request())
        .await
    else {
        panic!("a tool whose type is not the advisor type is not the advisor tool")
    };
    let (custom_tool_class, custom_tool_message) = raise_class(custom_tool_error);
    assert_eq!(custom_tool_class, "ValueError");
    assert_eq!(
        custom_tool_message,
        "handle() called but no advisor_20260301 tool found in tools list"
    );

    let empty_model = Fixture::new(Some(vec![advisor_tool("", None)]));
    let Err(empty_model_error) = advisor_handler
        .handle(&empty_model.interceptor_request())
        .await
    else {
        panic!("the advisor tool's model must not be empty")
    };
    let (empty_model_class, empty_model_message) = raise_class(empty_model_error);
    assert_eq!(empty_model_class, "ValueError");
    assert_eq!(
        empty_model_message,
        "advisor tool definition must include a 'model' field specifying the advisor model"
    );
}

#[rstest]
#[case::model("model", "7", "model", "a string")]
#[case::max_uses("max_uses", r#""five""#, "max_uses", "an integer")]
#[case::api_key("api_key", "true", "api_key", "a string")]
#[case::api_base("api_base", "[]", "api_base", "a string")]
#[tokio::test]
async fn a_wrong_typed_advisor_field_names_the_field(
    #[case] key: &'static str,
    #[case] raw: &'static str,
    #[case] named: &'static str,
    #[case] expected: &'static str,
) {
    let tool = advisor_tool_with("advisor-1", None, vec![(key, json_value(raw))]);
    let fixture = Fixture::new(Some(vec![tool]));
    let harness = Arc::new(Harness::with_answers(Vec::new(), Vec::new()));
    let advisor_handler = handler(&harness, settings(true));

    let Err(error) = advisor_handler.handle(&fixture.interceptor_request()).await else {
        panic!("a wrong-typed advisor field must be refused")
    };
    match error {
        MessagesExecuteError::FieldType {
            field: named_field,
            expected: named_expected,
        } => {
            assert_eq!(named_field, named);
            assert_eq!(named_expected, expected);
        }
        other @ (MessagesExecuteError::Transform(_)
        | MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::Raised(_)
        | MessagesExecuteError::Classified(_)) => {
            panic!("a wrong-typed advisor field raises a field error, not {other}")
        }
    }
}
