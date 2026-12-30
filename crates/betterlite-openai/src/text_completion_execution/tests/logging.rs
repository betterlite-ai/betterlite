use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use crate::text_completion_transport::logging::{
    CompletionLogger as _, PreCallRecord, SecretHeaders,
};

struct Sink;

impl LogSink for Sink {
    fn emit(&self, _record: LogRecord) {}
}

fn state(redactor: &Redactor) -> LoggingState {
    let init: LoggingInit = serde_json::from_str(
        r#"{"model":"instruct","call_type":"text_completion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#,
    )
    .unwrap();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        redactor,
        || "generated".to_owned(),
        Duration::default,
    )
    .unwrap()
}

fn log_text_call(state: &mut LoggingState, redactor: &Redactor) {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: &Sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: state.start_time,
    };
    let mut logger = LogContext { state, env: &env };
    logger
        .pre_call(PreCallRecord {
            input: Vec::new(),
            api_key: None,
            headers: SecretHeaders(BTreeMap::from([(
                "x-private".to_owned(),
                "custom-deployment-credential".to_owned(),
            )])),
            api_base: None,
            complete_input_dict: serde_json::from_str(
                r#"{"model":"instruct","extra_headers":[["x-private","caller-credential"]]}"#,
            )
            .unwrap(),
        })
        .unwrap();
}

#[test]
fn call_logging_keeps_header_names_without_credentials() {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut state = state(&redactor);
    log_text_call(&mut state, &redactor);
    let Some(Json::Object(args)) = state.model_call_details.get("additional_args") else {
        panic!("expected the logged arguments");
    };
    assert_eq!(
        args.get("headers"),
        Some(&serde_json::from_str(r#"{"x-private":"<redacted>"}"#).unwrap()),
    );
    assert_eq!(
        args.get("complete_input_dict"),
        Some(&serde_json::from_str(r#"{"model":"instruct"}"#).unwrap()),
    );
}
