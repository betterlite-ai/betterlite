#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::types::RoutingStrategy as ConfigStrategy;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::keys::usage_keys;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, RouterStream};
use betterlite_sdk::router_passthrough::logging::HopError;
use chrono::{DateTime, FixedOffset};
use rstest::rstest;
use serde_json::Number;

use super::{
    BooleanValue, ConvertError, ListValue, NativeErrorPayload, NumberValue, ObjectValue, TextValue,
    batch_answer, field, generic_request, object_text,
};
use crate::completion::setup::outbound_client;
use crate::router_call::assembly::Assembled;
use crate::router_call::executors::generic_executors;
use crate::router_call::native::with_callbacks;
use crate::router_call::settings::entries::sanitized_entry;
use crate::router_call::settings::parse::present;
use crate::router_call::settings::{self, RouterConfig};

const EVERY_SETTING: &str = r#"{
    "model_list": [{
        "model_name": "gpt-group",
        "litellm_params": {"model": "openai/gpt-4o", "api_base": "https://example.test"},
        "model_info": {"id": "dep-1"},
        "tag": "first"
    }],
    "routing_strategy": "simple-shuffle",
    "num_retries": 4,
    "retry_policy": {"BadRequestErrorRetries": 2},
    "fallbacks": [{"gpt-group": ["backup"]}],
    "context_window_fallbacks": [{"gpt-group": ["claude"]}],
    "content_policy_fallbacks": [{"gpt-group": ["safe"]}],
    "cache_responses": true,
    "default_priority": 7,
    "default_litellm_params": {"max_retries": 1},
    "expose_router_debug_in_errors": true,
    "timeout": 12.5,
    "allowed_fails": 6,
    "cooldown_time": 9.5
}"#;

struct EmptyStream {
    closed: bool,
}

#[async_trait]
impl RouterStream for EmptyStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.closed = true;
        Ok(None)
    }

    async fn close(&mut self) {
        self.closed = true;
    }

    fn hidden_params(&self) -> JsonObject {
        JsonObject::from([(String::from("closed"), Json::Bool(self.closed))])
    }
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn number(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn parse_settings(text: &str) -> RouterConfig {
    settings::parse_with_environment(text, BTreeMap::new()).unwrap()
}

fn invalid_settings(text: &str) -> ConvertError {
    match settings::parse_with_environment(text, BTreeMap::new()) {
        Err(error) => error,
        Ok(_) => panic!("the invalid settings were accepted"),
    }
}

fn field_error(text: &str) -> (&'static str, &'static str) {
    let error = invalid_settings(text);
    if let ConvertError::Field { field, expected } = &error {
        return (*field, *expected);
    }
    panic!("the error is not a field error: {error}");
}

fn assert_field_errors(cases: &[(&str, &str, &str)]) {
    for (text, field, expected) in cases {
        assert_eq!(field_error(text), (*field, *expected));
    }
}

fn assert_unknown_setting(text: &str, key: &str) {
    let error = invalid_settings(text);
    if let ConvertError::UnknownSetting(actual) = &error {
        assert_eq!(actual.as_str(), key);
        assert!(error.to_string().contains(key));
        return;
    }
    panic!("the error is not an unknown setting: {error}");
}

fn assert_settings_error(text: &str, expected: &str) {
    let error = invalid_settings(text);
    assert!(error.source().is_some(), "missing source for {error}");
    assert!(
        error.to_string().contains(expected),
        "the message {error:?} does not name {expected}"
    );
}

fn assert_settings_errors(cases: &[(&str, &str)]) {
    for (text, expected) in cases {
        assert_settings_error(text, expected);
    }
}

fn assert_request_field<T>(result: Result<Option<T>, ConvertError>, field: &str, expected: &str) {
    let Err(error) = result else {
        panic!("the malformed field {field} was accepted")
    };
    if let ConvertError::Field {
        field: actual,
        expected: actual_expected,
    } = &error
    {
        assert_eq!(*actual, field);
        assert_eq!(*actual_expected, expected);
        return;
    }
    panic!("the error for {field} is not a field error: {error}");
}

fn object_of(value: &Json) -> &JsonObject {
    let Json::Object(fields) = value else {
        panic!("the value is not an object: {value:?}");
    };
    fields
}

fn context(message: &str, model: Option<&str>, provider: Option<&str>) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: model.map(str::to_owned),
        provider: provider.map(str::to_owned),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

fn rate_limited() -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ErrorContext {
            max_retries: Some(2_u32),
            ..context("rate limited", Some("gpt-4o"), Some("openai"))
        },
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::from([(String::from("retry-after"), String::from("5"))]),
    }))
}

fn generic_field_error(text: &str) -> (&'static str, &'static str) {
    let Err(error) = generic_request(text) else {
        panic!("the malformed generic request was accepted")
    };
    if let ConvertError::Field { field, expected } = &error {
        return (*field, *expected);
    }
    panic!("the generic request error is not a field error: {error}");
}

include!("tests/settings.rs");
include!("tests/request.rs");
include!("tests/errors.rs");
