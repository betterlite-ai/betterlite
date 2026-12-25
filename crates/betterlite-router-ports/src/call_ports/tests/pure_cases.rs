use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::fallback_plans;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_categories::contracts::RefusalResponse;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::routing_retries::attempt::ProviderFailure;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_passthrough::logging::HopError;

use super::support::{
    NO_ROUTER, assert_seconds, bad_request, deployments_config, json, seconds_of, with_backup,
};
use crate::call_ports::chains::{
    ProviderTables, RefusalCall, attempted_from, chain_json, decode_chain, override_chain,
    refusal_available, refusal_chain,
};
use crate::call_ports::errors::{
    fallback_error, generic_from_router, retry_skip_id, router_from_generic,
};
use crate::call_ports::timeouts::{
    apply_defaults, blocking_timeout, is_effective, passthrough_timeout,
};
use crate::completion_ports::error_classes::context;
use crate::router_source::NoRouter;

#[test]
fn chains_decode_and_overrides() {
    let valid = decode_chain(&json(r#"[{"chat":["backup"]}]"#));
    assert_eq!(valid.len(), 1);
    assert_eq!(chain_json(&valid), json(r#"[{"chat":["backup"]}]"#));
    assert!(decode_chain(&json("\"broken\"")).is_empty());
    assert_eq!(chain_json(&[]), Json::Null);
    let empty_request = RequestMap::new();
    assert!(override_chain(&empty_request, "fallbacks").is_none());
    let null_request = RequestMap::from([(String::from("fallbacks"), Json::Null)]);
    let empty_override = override_chain(&null_request, "fallbacks").unwrap();
    assert!(empty_override.is_empty());
    let list_request =
        RequestMap::from([(String::from("fallbacks"), json(r#"[{"chat":["backup"]}]"#))]);
    assert_eq!(override_chain(&list_request, "fallbacks").unwrap().len(), 1);
    let invalid_request =
        RequestMap::from([(String::from("fallbacks"), Json::Text(String::from("bad")))]);
    assert!(
        override_chain(&invalid_request, "fallbacks")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn refusal_chain_rules() {
    let configured = decode_chain(&json(r#"[{"chat":["backup"]}]"#));
    let empty_request = RequestMap::new();
    let from_config =
        refusal_chain(&empty_request, "content_policy_fallbacks", &configured).unwrap();
    assert_eq!(from_config.len(), 1);
    assert!(refusal_chain(&empty_request, "content_policy_fallbacks", &[]).is_none());
    let null_request = RequestMap::from([(String::from("content_policy_fallbacks"), Json::Null)]);
    assert!(refusal_chain(&null_request, "content_policy_fallbacks", &configured).is_none());
    let list_request = RequestMap::from([(
        String::from("content_policy_fallbacks"),
        json(r#"[{"chat":["backup"]}]"#),
    )]);
    assert_eq!(
        refusal_chain(&list_request, "content_policy_fallbacks", &configured)
            .unwrap()
            .len(),
        1
    );
    let invalid_request = RequestMap::from([(
        String::from("content_policy_fallbacks"),
        Json::Text(String::from("bad")),
    )]);
    assert!(
        refusal_chain(&invalid_request, "content_policy_fallbacks", &configured)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn attempted_targets_parse() {
    assert!(attempted_from(&RequestMap::new(), "chat").is_none());
    let non_list = RequestMap::from([(
        String::from(ATTEMPTED_TARGETS),
        Json::Text(String::from("chat")),
    )]);
    assert!(attempted_from(&non_list, "chat").is_none());
    let list_request = RequestMap::from([(
        String::from(ATTEMPTED_TARGETS),
        Json::List(vec![Json::Text(String::from("other")), Json::Bool(true)]),
    )]);
    let attempted = attempted_from(&list_request, "chat").unwrap();
    assert!(attempted.keys.contains("chat"));
    assert!(attempted.keys.contains("other"));
    assert_eq!(attempted.keys.len(), 2);
}

#[test]
fn provider_names_exposed() {
    let router = with_backup();
    let loaded = router.lookup.model_cost.load();
    let tables = ProviderTables::new(&router, &loaded);
    let names = tables.provider_names();
    assert!(names.known_model_names.contains("chat"));
    assert!(names.known_model_names.contains("backup"));
    let settings = fallback_plans::Settings {
        fallbacks: Vec::new(),
        context_window_fallbacks: Vec::new(),
        content_policy_fallbacks: Vec::new(),
        max_fallbacks: 5,
        expose_router_debug_in_errors: false,
    };
    let request = RequestMap::from([(
        String::from("content_policy_fallbacks"),
        json(r#"[{"chat":[]}]"#),
    )]);
    let call = RefusalCall(
        "anthropic_messages",
        RefusalResponse::RefusalWithStopDetails,
    );
    assert!(refusal_available(
        &request, "chat", &settings, &names, &call
    ));
}

#[test]
fn failure_context_fields() {
    let error_context = context(String::from("boom"), Some("chat"), Some("openai"));
    assert_eq!(error_context.message, "boom");
    assert_eq!(error_context.model.as_deref(), Some("chat"));
    assert_eq!(error_context.provider.as_deref(), Some("openai"));
    assert_eq!(error_context.max_retries, None);
    assert_eq!(error_context.num_retries, None);
    assert_eq!(error_context.body_type, None);
    assert_eq!(error_context.body_param, None);
    assert_eq!(error_context.body_code, None);
}

#[test]
fn router_from_generic_causes() {
    let unknown = router_from_generic(GenericError::UnknownCallType(String::from("embedding")));
    assert_eq!(
        class_message(&unknown.class),
        "no executor is registered for the call type embedding"
    );
    let failed = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(bad_request("boom")),
        failed_deployment_id: Some(String::from("dep-a")),
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let from_class = router_from_generic(failed);
    assert_eq!(class_name(&from_class.class), "BadRequestError");
    assert_eq!(from_class.failed_deployment_id.as_deref(), Some("dep-a"));
    let skipped = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(bad_request("boom")),
        failed_deployment_id: Some(String::from("dep-a")),
        retry_skip_deployment_id: Some(String::from("dep-b")),
        response_headers: None,
    }));
    assert_eq!(
        router_from_generic(skipped).failed_deployment_id.as_deref(),
        Some("dep-b")
    );
}

#[test]
fn generic_cause_messages_hop() {
    let messages = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Messages {
            class: bad_request("messages broke"),
            error: Arc::new(MessagesExecuteError::AdvisorNotBuilt),
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let from_messages = router_from_generic(messages);
    assert_eq!(class_name(&from_messages.class), "BadRequestError");
    assert_eq!(class_message(&from_messages.class), "messages broke");
    let hop = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Hop {
            class: bad_request("hop broke"),
            error: Arc::new(HopError::Argument(GenericError::UnknownCallType(
                String::from("inner"),
            ))),
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    assert_eq!(class_message(&router_from_generic(hop).class), "hop broke");
}

#[test]
fn generic_cause_arguments() {
    let passthrough = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Passthrough(PassthroughCallError::ProviderNotFound(String::from(
            "openai",
        ))),
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    assert_eq!(
        class_message(&router_from_generic(passthrough).class),
        "Provider openai not found"
    );
    let argument = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: String::from("messages"),
            expected: "a list",
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    assert_eq!(
        class_message(&router_from_generic(argument).class),
        "the messages argument is not a list"
    );
}

#[test]
fn generic_from_router_roundtrip() {
    let mut error = RouterError::from(bad_request("boom"));
    error.failed_deployment_id = Some(String::from("dep-a"));
    let converted = generic_from_router(error, Some(String::from("dep-b")));
    let GenericError::Failed(failure) = converted else {
        panic!("expected a failed generic error");
    };
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-a"));
    assert_eq!(failure.retry_skip_deployment_id.as_deref(), Some("dep-b"));
    let FailureCause::Class(class) = failure.cause else {
        panic!("expected a class cause");
    };
    assert_eq!(class_message(&class), "boom");
    let from_absent = GenericError::from(NoRouter);
    assert_eq!(
        class_message(&router_from_generic(from_absent).class),
        NO_ROUTER
    );
}

#[test]
fn retry_skip_id_rules() {
    assert!(retry_skip_id(&RequestMap::new()).is_none());
    let text_model =
        RequestMap::from([(String::from("model_info"), Json::Text(String::from("id")))]);
    assert!(retry_skip_id(&text_model).is_none());
    let no_id = RequestMap::from([(String::from("model_info"), json(r#"{"other":"x"}"#))]);
    assert!(retry_skip_id(&no_id).is_none());
    let number_id = RequestMap::from([(String::from("model_info"), json(r#"{"id":7}"#))]);
    assert!(retry_skip_id(&number_id).is_none());
    let empty_id = RequestMap::from([(String::from("model_info"), json(r#"{"id":""}"#))]);
    assert!(retry_skip_id(&empty_id).is_none());
    let valid = RequestMap::from([(String::from("model_info"), json(r#"{"id":"dep-a"}"#))]);
    assert_eq!(retry_skip_id(&valid).as_deref(), Some("dep-a"));
}

#[test]
fn fallback_error_catalog() {
    let provider = fallback_error(FallbackError::Provider(Box::new(ProviderFailure {
        error: bad_request("provider failed"),
        deployment_id: Some(String::from("dep-a")),
        deployment_num_retries: None,
        retry_after: None,
    })));
    assert_eq!(class_name(&provider.class), "BadRequestError");
    assert_eq!(class_message(&provider.class), "provider failed");
    // the exception keeps failed_deployment_id, which the fallback cooldown and the caller read
    assert_eq!(provider.failed_deployment_id.as_deref(), Some("dep-a"));
    let unhealthy = fallback_error(FallbackError::Routing(Box::new(RoutingError::Catalog(
        CatalogLookupError::NoHealthyDeployments {
            model: String::from("chat"),
        },
    ))));
    assert_eq!(class_name(&unhealthy.class), "BadRequestError");
    let ErrorClass::BadRequest(details) = &unhealthy.class else {
        panic!("expected a bad request error");
    };
    assert_eq!(details.model.as_deref(), Some("chat"));
    assert_eq!(details.provider.as_deref(), Some(""));
    assert!(details.message.contains("model=chat"));
    let strategy = fallback_error(FallbackError::Routing(Box::new(RoutingError::Catalog(
        CatalogLookupError::OnlyStrategyMarkers {
            model: String::from("chat"),
        },
    ))));
    assert!(class_message(&strategy.class).contains("strategy router marker"));
    let ambiguous = fallback_error(FallbackError::Routing(Box::new(RoutingError::Catalog(
        CatalogLookupError::AmbiguousTeams {
            model: String::from("chat"),
        },
    ))));
    assert!(class_message(&ambiguous.class).contains("multiple teams"));
}

#[test]
fn fallback_error_routing_markers() {
    let reserved = fallback_error(FallbackError::Routing(Box::new(RoutingError::Catalog(
        CatalogLookupError::Reserved {
            message: String::from("reserved now"),
        },
    ))));
    assert_eq!(class_name(&reserved.class), "Exception");
    assert_eq!(class_message(&reserved.class), "reserved now");
    let not_built = fallback_error(FallbackError::Routing(Box::new(RoutingError::NotBuilt {
        entry: "strategy",
    })));
    assert_eq!(class_name(&not_built.class), "Exception");
    assert_eq!(
        class_message(&not_built.class),
        "the strategy routing entry is not built"
    );
}

#[test]
fn fallback_error_exhausted() {
    let exhausted = NoDeployment::new(
        String::from("chat"),
        30.0_f64,
        false,
        vec![String::from("dep-a")],
        vec![String::from("dep-a")],
    );
    let rate = fallback_error(FallbackError::Routing(Box::new(
        RoutingError::NoDeployment(exhausted),
    )));
    assert_eq!(class_name(&rate.class), "APIError");
    let ErrorClass::Api(details) = &rate.class else {
        panic!("expected an api error");
    };
    assert_eq!(details.status, 429);
    assert_eq!(details.context.model.as_deref(), Some("chat"));
    assert_eq!(details.context.provider.as_deref(), Some(""));
    assert_eq!(
        details.context.body_type.as_deref(),
        Some("all_deployments_in_cooldown")
    );
}

#[test]
fn fallback_error_limited() {
    let limited = NoDeployment::new(
        String::from("chat"),
        0.0_f64,
        false,
        Vec::new(),
        vec![String::from("dep-b")],
    );
    let normal = fallback_error(FallbackError::Routing(Box::new(
        RoutingError::NoDeployment(limited),
    )));
    assert_eq!(class_name(&normal.class), "APIError");
    let ErrorClass::Api(normal_details) = &normal.class else {
        panic!("expected an api error");
    };
    assert_eq!(
        normal_details.context.body_type.as_deref(),
        Some("rate_limit_error")
    );
}

#[test]
fn fallback_error_timeouts() {
    let expired = fallback_error(FallbackError::Timeout(TimeoutError::DeadlineExpired));
    assert_eq!(class_name(&expired.class), "Timeout");
    assert_eq!(class_status(&expired.class), Some(408_u16));
    let ErrorClass::Timeout(details) = &expired.class else {
        panic!("expected a timeout error");
    };
    assert_eq!(details.context.message, "the routing deadline has expired");
    assert_eq!(details.context.provider.as_deref(), Some(""));
    assert_eq!(details.context.model, None);
    assert_eq!(details.original_status.0, 408_u16);
    let attempt = fallback_error(FallbackError::Timeout(TimeoutError::AttemptExpired));
    assert_eq!(class_status(&attempt.class), Some(408_u16));
    let cancelled = fallback_error(FallbackError::Timeout(TimeoutError::Cancelled));
    assert_eq!(class_name(&cancelled.class), "Exception");
    assert_eq!(class_status(&cancelled.class), None);
    let negative = fallback_error(FallbackError::Timeout(TimeoutError::Negative {
        field: String::from("timeout"),
        seconds: -1.0_f64,
    }));
    assert_eq!(
        class_message(&negative.class),
        "timeout is a negative number of seconds: -1"
    );
    let non_finite = fallback_error(FallbackError::Timeout(TimeoutError::NotFinite {
        field: String::from("timeout"),
        seconds: f64::NAN,
    }));
    assert_eq!(
        class_message(&non_finite.class),
        "timeout is not a finite number of seconds: NaN"
    );
}

#[test]
fn fallback_error_fields() {
    let source = Duration::try_from_secs_f64(f64::NAN).unwrap_err();
    let source_text = source.to_string();
    let seconds = f64::NAN;
    let expected = format!("the retry backoff of {seconds} seconds failed: {source_text}");
    let backoff = fallback_error(FallbackError::Backoff { seconds, source });
    assert_eq!(class_message(&backoff.class), expected);
    let invalid = fallback_error(FallbackError::InvalidField {
        field: String::from("messages"),
        expected: "a list",
    });
    assert_eq!(class_name(&invalid.class), "BadRequestError");
    assert_eq!(class_status(&invalid.class), Some(400_u16));
    assert_eq!(
        class_message(&invalid.class),
        "the request field messages must be a list"
    );
    let unsupported = fallback_error(FallbackError::Unsupported { feature: "mcp" });
    assert_eq!(class_name(&unsupported.class), "Exception");
    assert_eq!(
        class_message(&unsupported.class),
        "the mcp fallback successor is not executed by the fallback engine"
    );
}

#[test]
fn is_effective_levels() {
    assert!(!is_effective(None));
    assert!(!is_effective(Some(&Json::Null)));
    assert!(!is_effective(Some(&Json::Bool(false))));
    assert!(is_effective(Some(&Json::Bool(true))));
    assert!(!is_effective(Some(&json("0"))));
    assert!(is_effective(Some(&json("1"))));
    assert!(!is_effective(Some(&json("\"\""))));
    assert!(is_effective(Some(&json("\"x\""))));
    assert!(!is_effective(Some(&json("[]"))));
    assert!(is_effective(Some(&json("[1]"))));
    assert!(!is_effective(Some(&json("{}"))));
    assert!(is_effective(Some(&json(r#"{"a":1}"#))));
}

#[test]
fn passthrough_timeout_requests() {
    let mut config = deployments_config(JsonObject::new());
    assert_seconds(
        seconds_of(passthrough_timeout(&RequestMap::new(), &JsonObject::new(), &config).unwrap()),
        600.0_f64,
    );
    config.pass_through_timeout = Some(12.5_f64);
    assert_seconds(
        seconds_of(passthrough_timeout(&RequestMap::new(), &JsonObject::new(), &config).unwrap()),
        12.5_f64,
    );
    let timeout_request = RequestMap::from([(String::from("timeout"), json("5"))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&timeout_request, &JsonObject::new(), &config).unwrap()),
        5.0_f64,
    );
    let request_timeout = RequestMap::from([(String::from("request_timeout"), json("9"))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&request_timeout, &JsonObject::new(), &config).unwrap()),
        9.0_f64,
    );
    let null_timeout = RequestMap::from([(String::from("timeout"), Json::Null)]);
    assert_seconds(
        seconds_of(passthrough_timeout(&null_timeout, &JsonObject::new(), &config).unwrap()),
        12.5_f64,
    );
    let bool_timeout = RequestMap::from([(String::from("timeout"), Json::Bool(true))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&bool_timeout, &JsonObject::new(), &config).unwrap()),
        1.0_f64,
    );
    let false_timeout = RequestMap::from([(String::from("timeout"), Json::Bool(false))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&false_timeout, &JsonObject::new(), &config).unwrap()),
        0.0_f64,
    );
}

#[test]
fn passthrough_timeout_streams() {
    let config = deployments_config(JsonObject::new());
    let stream_request = RequestMap::from([
        (String::from("stream"), Json::Bool(true)),
        (
            String::from("stream_timeout"),
            Json::Text(String::from("6.5")),
        ),
    ]);
    assert_seconds(
        seconds_of(passthrough_timeout(&stream_request, &JsonObject::new(), &config).unwrap()),
        6.5_f64,
    );
    let deployment_stream = JsonObject::from([(String::from("stream_timeout"), json("7"))]);
    let bare_stream = RequestMap::from([(String::from("stream"), Json::Bool(true))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&bare_stream, &deployment_stream, &config).unwrap()),
        7.0_f64,
    );
    let deployment_timeout = JsonObject::from([
        (String::from("timeout"), json("8")),
        (String::from("request_timeout"), json("9")),
    ]);
    assert_seconds(
        seconds_of(passthrough_timeout(&RequestMap::new(), &deployment_timeout, &config).unwrap()),
        8.0_f64,
    );
    let request_only = JsonObject::from([(String::from("request_timeout"), json("10"))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&RequestMap::new(), &request_only, &config).unwrap()),
        10.0_f64,
    );
}

#[test]
fn passthrough_timeout_router() {
    let mut config = deployments_config(JsonObject::new());
    config.stream_timeout = Some(10.0_f64);
    config.request_timeout = Some(11.0_f64);
    let bare_stream = RequestMap::from([(String::from("stream"), Json::Bool(true))]);
    assert_seconds(
        seconds_of(passthrough_timeout(&bare_stream, &JsonObject::new(), &config).unwrap()),
        10.0_f64,
    );
    let mut request_only = deployments_config(JsonObject::new());
    request_only.request_timeout = Some(11.0_f64);
    assert_seconds(
        seconds_of(passthrough_timeout(&bare_stream, &JsonObject::new(), &request_only).unwrap()),
        11.0_f64,
    );
}

#[test]
fn passthrough_timeout_explicit() {
    let bare_stream = RequestMap::from([(String::from("stream"), Json::Bool(true))]);
    let mut defaults_config = deployments_config(JsonObject::from([(
        String::from("stream_timeout"),
        json("13"),
    )]));
    defaults_config.pass_through_timeout = Some(12.0_f64);
    assert_seconds(
        seconds_of(
            passthrough_timeout(&bare_stream, &JsonObject::new(), &defaults_config).unwrap(),
        ),
        13.0_f64,
    );
    let mut explicit = deployments_config(JsonObject::new());
    explicit.explicit_timeout = Some(15.0_f64);
    assert_seconds(
        seconds_of(passthrough_timeout(&RequestMap::new(), &JsonObject::new(), &explicit).unwrap()),
        15.0_f64,
    );
    let mut configured = deployments_config(JsonObject::new());
    configured.configured_request_timeout = Some(21.0_f64);
    assert_seconds(
        seconds_of(
            passthrough_timeout(&RequestMap::new(), &JsonObject::new(), &configured).unwrap(),
        ),
        21.0_f64,
    );
}

#[test]
fn passthrough_timeout_errors() {
    let config = deployments_config(JsonObject::new());
    let bad_text = RequestMap::from([(String::from("timeout"), Json::Text(String::from("abc")))]);
    let text_error = passthrough_timeout(&bad_text, &JsonObject::new(), &config).unwrap_err();
    assert_eq!(
        class_message(&text_error.class),
        "kwargs.timeout is not a number of seconds: abc"
    );
    let bad_list = RequestMap::from([
        (String::from("stream"), Json::Bool(true)),
        (String::from("stream_timeout"), json("[8]")),
    ]);
    let list_error = passthrough_timeout(&bad_list, &JsonObject::new(), &config).unwrap_err();
    assert_eq!(
        class_message(&list_error.class),
        "kwargs.stream_timeout is not a number of seconds: [8]"
    );
    let mut non_finite = deployments_config(JsonObject::new());
    non_finite.pass_through_timeout = Some(f64::NAN);
    let finite_error =
        passthrough_timeout(&RequestMap::new(), &JsonObject::new(), &non_finite).unwrap_err();
    assert_eq!(
        class_message(&finite_error.class),
        "the timeout NaN is not a finite number"
    );
}

#[test]
fn blocking_timeout_fields() {
    let config = deployments_config(JsonObject::new());
    assert_eq!(
        blocking_timeout(&RequestMap::new(), &JsonObject::new(), &config).unwrap(),
        Json::Null
    );
    let timeout_request = RequestMap::from([(String::from("timeout"), json("5"))]);
    assert_seconds(
        seconds_of(blocking_timeout(&timeout_request, &JsonObject::new(), &config).unwrap()),
        5.0_f64,
    );
    let request_timeout = RequestMap::from([(String::from("request_timeout"), json("6"))]);
    assert_seconds(
        seconds_of(blocking_timeout(&request_timeout, &JsonObject::new(), &config).unwrap()),
        6.0_f64,
    );
    let deployment_timeout = JsonObject::from([(String::from("timeout"), json("7"))]);
    assert_seconds(
        seconds_of(blocking_timeout(&RequestMap::new(), &deployment_timeout, &config).unwrap()),
        7.0_f64,
    );
    let deployment_request = JsonObject::from([(String::from("request_timeout"), json("8"))]);
    assert_seconds(
        seconds_of(blocking_timeout(&RequestMap::new(), &deployment_request, &config).unwrap()),
        8.0_f64,
    );
}

#[test]
fn blocking_timeout_router_defaults() {
    let mut router_default = deployments_config(JsonObject::new());
    router_default.timeout = Some(30.0_f64);
    assert_seconds(
        seconds_of(
            blocking_timeout(&RequestMap::new(), &JsonObject::new(), &router_default).unwrap(),
        ),
        30.0_f64,
    );
    let default_timeout =
        deployments_config(JsonObject::from([(String::from("timeout"), json("31"))]));
    assert_seconds(
        seconds_of(
            blocking_timeout(&RequestMap::new(), &JsonObject::new(), &default_timeout).unwrap(),
        ),
        31.0_f64,
    );
}

#[test]
fn blocking_timeout_defaults() {
    let mut explicit = deployments_config(JsonObject::new());
    explicit.explicit_timeout = Some(9.0_f64);
    assert_seconds(
        seconds_of(blocking_timeout(&RequestMap::new(), &JsonObject::new(), &explicit).unwrap()),
        9.0_f64,
    );
    let mut router_request = deployments_config(JsonObject::new());
    router_request.request_timeout = Some(10.0_f64);
    assert_seconds(
        seconds_of(
            blocking_timeout(&RequestMap::new(), &JsonObject::new(), &router_request).unwrap(),
        ),
        10.0_f64,
    );
}

#[test]
fn blocking_timeout_streams() {
    let mut config = deployments_config(JsonObject::new());
    config.stream_timeout = Some(11.0_f64);
    config.timeout = Some(14.0_f64);
    let no_stream = RequestMap::from([(String::from("stream"), Json::Bool(false))]);
    assert_seconds(
        seconds_of(blocking_timeout(&no_stream, &JsonObject::new(), &config).unwrap()),
        14.0_f64,
    );
    let stream_request = RequestMap::from([(String::from("stream"), Json::Bool(true))]);
    assert_seconds(
        seconds_of(blocking_timeout(&stream_request, &JsonObject::new(), &config).unwrap()),
        11.0_f64,
    );
    let deployment_stream = JsonObject::from([(String::from("stream_timeout"), json("12"))]);
    assert_eq!(
        blocking_timeout(
            &no_stream,
            &deployment_stream,
            &deployments_config(JsonObject::new())
        )
        .unwrap(),
        Json::Null
    );
    assert_seconds(
        seconds_of(
            blocking_timeout(
                &stream_request,
                &deployment_stream,
                &deployments_config(JsonObject::new()),
            )
            .unwrap(),
        ),
        12.0_f64,
    );
}

#[test]
fn blocking_timeout_sources() {
    let request_stream = RequestMap::from([
        (String::from("stream"), Json::Bool(true)),
        (String::from("stream_timeout"), json("13")),
    ]);
    assert_seconds(
        seconds_of(
            blocking_timeout(
                &request_stream,
                &JsonObject::new(),
                &deployments_config(JsonObject::new()),
            )
            .unwrap(),
        ),
        13.0_f64,
    );
    let deployment_stream = JsonObject::from([(String::from("stream_timeout"), json("12"))]);
    let stream_request = RequestMap::from([(String::from("stream"), Json::Bool(true))]);
    let mut lower_router = deployments_config(JsonObject::new());
    lower_router.request_timeout = Some(10.0_f64);
    assert_seconds(
        seconds_of(blocking_timeout(&stream_request, &deployment_stream, &lower_router).unwrap()),
        12.0_f64,
    );
}

#[test]
fn blocking_timeout_errors() {
    let config = deployments_config(JsonObject::new());
    let bad_request_map =
        RequestMap::from([(String::from("timeout"), Json::Text(String::from("bad")))]);
    let text_error = blocking_timeout(&bad_request_map, &JsonObject::new(), &config).unwrap_err();
    assert_eq!(
        class_message(&text_error.class),
        "kwargs.timeout is not a number of seconds: bad"
    );
    let mut non_finite = deployments_config(JsonObject::new());
    non_finite.explicit_timeout = Some(f64::NAN);
    let finite_error =
        blocking_timeout(&RequestMap::new(), &JsonObject::new(), &non_finite).unwrap_err();
    assert_eq!(
        class_message(&finite_error.class),
        "the timeout NaN is not a finite number"
    );
}

#[test]
fn apply_defaults_merges() {
    let mut request = RequestMap::from([
        (String::from("existing"), json("1")),
        (
            String::from("metadata"),
            json(r#"{"same":"request","keep":"yes"}"#),
        ),
    ]);
    let defaults = JsonObject::from([
        (String::from("existing"), json("2")),
        (String::from("added"), json("3")),
        (String::from("nulled"), Json::Null),
        (
            String::from("metadata"),
            json(r#"{"same":"default","m":"x"}"#),
        ),
    ]);
    apply_defaults(&mut request, "metadata", &defaults).unwrap();
    assert_eq!(request.get("existing"), Some(&json("1")));
    assert_eq!(request.get("added"), Some(&json("3")));
    assert!(!request.contains_key("nulled"));
    let Some(Json::Object(fields)) = request.get("metadata") else {
        panic!("expected metadata fields");
    };
    assert_eq!(fields.get("same"), Some(&json("\"default\"")));
    assert_eq!(fields.get("keep"), Some(&json("\"yes\"")));
    assert_eq!(fields.get("m"), Some(&json("\"x\"")));
}

#[test]
fn apply_defaults_buckets() {
    let mut bare = RequestMap::new();
    apply_defaults(&mut bare, "litellm_metadata", &JsonObject::new()).unwrap();
    assert_eq!(
        bare.get("litellm_metadata"),
        Some(&Json::Object(JsonObject::new()))
    );
    let mut null_bucket = RequestMap::from([(String::from("metadata"), Json::Null)]);
    let defaults = JsonObject::from([(String::from("metadata"), Json::Null)]);
    apply_defaults(&mut null_bucket, "metadata", &defaults).unwrap();
    assert_eq!(
        null_bucket.get("metadata"),
        Some(&Json::Object(JsonObject::new()))
    );
}

#[test]
fn apply_defaults_errors() {
    let mut request = RequestMap::new();
    let bad_defaults =
        JsonObject::from([(String::from("metadata"), Json::Text(String::from("no")))]);
    let default_error = apply_defaults(&mut request, "metadata", &bad_defaults).unwrap_err();
    assert_eq!(
        class_message(&default_error.class),
        "the metadata default must be an object"
    );
    let mut bad_bucket = RequestMap::from([(
        String::from("litellm_metadata"),
        Json::Text(String::from("no")),
    )]);
    let bucket_error =
        apply_defaults(&mut bad_bucket, "litellm_metadata", &JsonObject::new()).unwrap_err();
    assert_eq!(
        class_message(&bucket_error.class),
        "the litellm_metadata value must be an object"
    );
}
