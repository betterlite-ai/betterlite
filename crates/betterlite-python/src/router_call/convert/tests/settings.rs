#[test]
fn settings_defaults_follow_litellm() {
    let config = parse_settings("{}");
    assert_router_defaults(&config);
    assert_sdk_defaults(&config);
}

fn assert_router_defaults(config: &RouterConfig) {
    assert!(config.config.model_list.is_empty());
    assert!(config.config.router_settings.routing_strategy.is_none());
    assert!(config.config.router_settings.num_retries.is_none());
    assert!(config.config.router_settings.timeout.is_none());
    assert!(config.config.router_settings.allowed_fails.is_none());
    assert!(config.config.router_settings.cooldown_time.is_none());
    assert!(config.config.router_settings.fallbacks.is_empty());
    assert_eq!(config.routing_strategy, RoutingStrategy::SimpleShuffle);
    assert!(config.retry_policy.is_none());
}

fn assert_sdk_defaults(config: &RouterConfig) {
    assert!(!config.settings.cache_responses);
    assert_eq!(config.settings.default_priority, None);
    assert!(!config.settings.expose_router_debug_in_errors);
    assert_eq!(config.settings.fallbacks, Json::Null);
    assert_eq!(config.settings.context_window_fallbacks, Json::Null);
    assert_eq!(config.settings.content_policy_fallbacks, Json::Null);
    assert_eq!(
        config.settings.default_litellm_params,
        object(r#"{"timeout": null, "max_retries": 0, "metadata": {"caching_groups": null}}"#)
    );
}

#[test]
fn settings_default_limits_and_fallbacks() {
    let config = parse_settings("{}");
    assert_eq!(config.config.sections.retry_policy.num_retries, 2_i64);
    assert_eq!(
        config.config.sections.cooldown_decisions.allowed_fails,
        3_u32
    );
    let seconds = config.config.sections.cooldown_decisions.cooldown_time;
    assert_eq!(seconds.to_bits(), 5.0_f64.to_bits());
    assert_eq!(config.config.sections.fallback_plans.max_fallbacks, 5_i64);
    assert!(config.config.sections.fallback_plans.fallbacks.is_empty());
    assert!(
        !config
            .config
            .sections
            .fallback_plans
            .expose_router_debug_in_errors
    );
    assert!(
        config
            .config
            .sections
            .request_scheduler
            .default_priority
            .is_none()
    );
}

#[test]
fn settings_default_router_parts() {
    let config = parse_settings("{}");
    assert!(config.environment.is_empty());
    assert!(config.parts.entries.is_empty());
    assert!(config.parts.settings.routing_strategy.is_none());
    assert!(!config.parts.cache_responses);
    assert!(config.parts.environment.is_empty());
    assert!(config.parts.model_group_alias.is_empty());
    assert!(config.parts.routing_groups.is_none());
    assert!(config.parts.search_tools.is_empty());
}

#[test]
fn settings_null_values_take_defaults() {
    let config = parse_settings(
        r#"{
            "model_list": null,
            "routing_strategy": null,
            "num_retries": null,
            "retry_policy": null,
            "fallbacks": null,
            "context_window_fallbacks": null,
            "content_policy_fallbacks": null,
            "cache_responses": null,
            "default_priority": null,
            "default_litellm_params": null,
            "expose_router_debug_in_errors": null,
            "timeout": null,
            "allowed_fails": null,
            "cooldown_time": null
        }"#,
    );
    assert_router_defaults(&config);
    assert_sdk_defaults(&config);
}

#[test]
fn settings_every_known_key_is_read() {
    let config = parse_settings(EVERY_SETTING);
    assert_eq!(config.parts.entries.len(), 1);
    let raw = &config.parts.entries[0];
    assert_eq!(raw.model_name, "gpt-group");
    assert_eq!(
        raw.model_info.get("id"),
        Some(&Json::Text(String::from("dep-1")))
    );
    assert_eq!(
        raw.litellm_params.get("api_base"),
        Some(&Json::Text(String::from("https://example.test")))
    );
    assert_eq!(raw.extra, object(r#"{"tag": "first"}"#));
    assert_config_deployment(&config);
    assert_eq!(config.routing_strategy, RoutingStrategy::SimpleShuffle);
    assert_eq!(
        config.config.router_settings.routing_strategy,
        Some(ConfigStrategy::SimpleShuffle)
    );
    assert!(config.parts.cache_responses);
    assert!(config.parts.environment.is_empty());
    assert_eq!(
        config.parts.settings.routing_strategy,
        Some(ConfigStrategy::SimpleShuffle)
    );
}

fn assert_config_deployment(config: &RouterConfig) {
    assert_eq!(config.config.model_list.len(), 1);
    let deployment = &config.config.model_list[0];
    assert_eq!(deployment.model_name, "gpt-group");
    assert_eq!(
        deployment.litellm_params.model.as_deref(),
        Some("openai/gpt-4o")
    );
    assert!(deployment.litellm_params.api_base.is_none());
    assert!(deployment.model_info.id.is_none());
}

#[test]
fn settings_router_keys_reach_config() {
    let config = parse_settings(EVERY_SETTING);
    assert_loaded_config(&config);
    assert_parts_settings(&config);
    assert!(config.settings.cache_responses);
    assert_eq!(config.settings.default_priority, Some(7_i64));
    assert!(config.settings.expose_router_debug_in_errors);
    assert_eq!(
        config.settings.fallbacks,
        json(r#"[{"gpt-group": ["backup"]}]"#)
    );
    assert_eq!(
        config.settings.context_window_fallbacks,
        json(r#"[{"gpt-group": ["claude"]}]"#)
    );
    assert_eq!(
        config.settings.content_policy_fallbacks,
        json(r#"[{"gpt-group": ["safe"]}]"#)
    );
    let defaults = &config.settings.default_litellm_params;
    assert_eq!(defaults.get("max_retries"), Some(&number(1)));
    assert_eq!(defaults.get("timeout"), Some(&json("12.5")));
    assert_eq!(
        defaults.get("metadata"),
        Some(&Json::Object(object(r#"{"caching_groups": null}"#)))
    );
}

fn assert_loaded_config(config: &RouterConfig) {
    assert_eq!(config.config.router_settings.num_retries, Some(4_u32));
    assert_eq!(config.config.router_settings.timeout, Some(12.5_f64));
    assert_eq!(config.config.router_settings.allowed_fails, Some(6_u32));
    assert_eq!(config.config.router_settings.cooldown_time, Some(9.5_f64));
    assert_eq!(config.config.router_settings.fallbacks.len(), 1);
    assert!(config.config.router_settings.fallbacks[0].contains_key("gpt-group"));
    assert_eq!(config.config.sections.retry_policy.num_retries, 4_i64);
    assert_eq!(
        config.config.sections.cooldown_decisions.allowed_fails,
        6_u32
    );
    let seconds = config.config.sections.cooldown_decisions.cooldown_time;
    assert_eq!(seconds.to_bits(), 9.5_f64.to_bits());
    assert_eq!(
        config.config.sections.request_scheduler.default_priority,
        Some(7_u8)
    );
    assert_eq!(config.config.sections.fallback_plans.fallbacks.len(), 1);
}

fn assert_parts_settings(config: &RouterConfig) {
    assert_eq!(config.parts.settings.num_retries, Some(4_u32));
    assert_eq!(config.parts.settings.timeout, Some(12.5_f64));
    assert_eq!(config.parts.settings.allowed_fails, Some(6_u32));
    assert_eq!(config.parts.settings.cooldown_time, Some(9.5_f64));
    assert_eq!(config.parts.settings.fallbacks.len(), 1);
    assert_eq!(
        config.retry_policy,
        Some(RetryPolicy {
            bad_request: Some(2_i64),
            authentication: None,
            timeout: None,
            rate_limit: None,
            content_policy: None,
            internal_server: None,
            service_unavailable: None,
            not_found: None,
            fallback: None,
        })
    );
}

#[test]
fn settings_unknown_key_is_refused_by_name() {
    assert_unknown_setting(
        r#"{"custom_routing_strategy": 1}"#,
        "custom_routing_strategy",
    );
    assert_unknown_setting(r#"{"num_retries": 4, "num_retry": 2}"#, "num_retry");
}

#[test]
fn settings_text_must_be_an_object() {
    assert_eq!(field_error("[1]"), ("the settings", "a JSON object"));
    assert_eq!(field_error("null"), ("the settings", "a JSON object"));
    let error = invalid_settings("{");
    if let ConvertError::Json { .. } = error {
        return;
    }
    panic!("the malformed text is not a JSON error");
}

#[test]
fn settings_wrongly_typed_values_name_the_field() {
    assert_field_errors(&[
        (r#"{"routing_strategy": 3}"#, "routing_strategy", "a string"),
        (r#"{"model_list": {}}"#, "model_list", "a list"),
        (r#"{"model_list": [1]}"#, "model_list", "a list of objects"),
        (
            r#"{"model_list": [null]}"#,
            "model_list",
            "a list of objects",
        ),
        (
            r#"{"model_list": [{"litellm_params": {}}]}"#,
            "model_name",
            "a string",
        ),
        (
            r#"{"model_list": [{"model_name": 1, "litellm_params": {}}]}"#,
            "model_name",
            "a string",
        ),
        (
            r#"{"model_list": [{"model_name": "g"}]}"#,
            "litellm_params",
            "a JSON object",
        ),
        (
            r#"{"model_list": [{"model_name": "g", "litellm_params": []}]}"#,
            "litellm_params",
            "a JSON object",
        ),
        (
            r#"{"model_list": [{"model_name": "g", "litellm_params": {}, "model_info": 1}]}"#,
            "model_info",
            "a JSON object",
        ),
    ]);
}

#[test]
fn settings_invalid_fallbacks_and_defaults_name_the_field() {
    assert_field_errors(&[
        (r#"{"fallbacks": {}}"#, "fallbacks", "a list"),
        (
            r#"{"context_window_fallbacks": 1}"#,
            "context_window_fallbacks",
            "a list",
        ),
        (
            r#"{"content_policy_fallbacks": true}"#,
            "content_policy_fallbacks",
            "a list",
        ),
        (r#"{"cache_responses": 1}"#, "cache_responses", "a boolean"),
        (
            r#"{"expose_router_debug_in_errors": "yes"}"#,
            "expose_router_debug_in_errors",
            "a boolean",
        ),
        (
            r#"{"default_litellm_params": []}"#,
            "default_litellm_params",
            "a JSON object",
        ),
        (
            r#"{"default_litellm_params": {"metadata": 1}}"#,
            "default_litellm_params.metadata",
            "a JSON object",
        ),
        (r#"{"retry_policy": "x"}"#, "retry_policy", "a JSON object"),
        (r#"{"timeout": false}"#, "timeout", "a number or a string"),
        (r#"{"timeout": []}"#, "timeout", "a number or a string"),
        (r#"{"timeout": {}}"#, "timeout", "a number or a string"),
    ]);
}

#[test]
fn settings_router_settings_types_fail_in_config() {
    assert_settings_errors(&[
        (r#"{"num_retries": "x"}"#, "num_retries"),
        (r#"{"num_retries": true}"#, "num_retries"),
        (r#"{"allowed_fails": "x"}"#, "allowed_fails"),
        (r#"{"cooldown_time": "x"}"#, "cooldown_time"),
        (r#"{"default_priority": false}"#, "default_priority"),
        (r#"{"default_priority": 300}"#, "default_priority"),
    ]);
}

#[test]
fn settings_routing_strategy_only_simple_shuffle() {
    let config = parse_settings(r#"{"routing_strategy": "simple-shuffle"}"#);
    assert_eq!(config.routing_strategy, RoutingStrategy::SimpleShuffle);
    assert_settings_error(r#"{"routing_strategy": "least-busy"}"#, "least-busy");
    assert_settings_error(r#"{"routing_strategy": "least-busy"}"#, "simple-shuffle");
    assert_settings_error(
        r#"{"routing_strategy": "unknown-strategy"}"#,
        "unknown-strategy",
    );
}

#[test]
fn settings_fallbacks_are_validated() {
    assert_settings_error(r#"{"fallbacks": [{}]}"#, "must have exactly one key");
    assert_settings_error(
        r#"{"content_policy_fallbacks": [{}]}"#,
        "must have exactly one key",
    );
    assert_settings_error(r#"{"fallbacks": ["bare"]}"#, "not a dictionary");
    let context = parse_settings(r#"{"context_window_fallbacks": [{}]}"#);
    assert_eq!(
        context.settings.context_window_fallbacks,
        Json::List(vec![Json::Object(JsonObject::new())])
    );
    let config = parse_settings(
        r#"{"fallbacks": [{"a": ["b"]}], "content_policy_fallbacks": [{"c": ["d"]}]}"#,
    );
    assert_eq!(config.settings.fallbacks, json(r#"[{"a": ["b"]}]"#));
    assert_eq!(
        config.settings.content_policy_fallbacks,
        json(r#"[{"c": ["d"]}]"#)
    );
    assert!(
        config
            .config
            .sections
            .fallback_plans
            .content_policy_fallbacks
            .is_empty()
    );
}

#[test]
fn settings_default_litellm_params_keep_caller_values() {
    let config = parse_settings(
        r#"{
            "default_litellm_params": {
                "timeout": 9,
                "max_retries": 7,
                "metadata": {"x": 1, "caching_groups": ["old"]}
            },
            "timeout": 30,
            "cache_responses": false,
            "expose_router_debug_in_errors": false
        }"#,
    );
    let defaults = &config.settings.default_litellm_params;
    assert_eq!(defaults.get("timeout"), Some(&number(9)));
    assert_eq!(defaults.get("max_retries"), Some(&number(7)));
    assert_eq!(
        defaults.get("metadata"),
        Some(&Json::Object(object(r#"{"x": 1, "caching_groups": null}"#)))
    );
    assert_eq!(config.config.router_settings.timeout, Some(30.0_f64));
    assert!(!config.settings.cache_responses);
    assert!(!config.settings.expose_router_debug_in_errors);
}

#[test]
fn settings_default_litellm_params_null_metadata_takes_default() {
    let config = parse_settings(r#"{"default_litellm_params": {"metadata": null}}"#);
    assert_eq!(
        config.settings.default_litellm_params.get("metadata"),
        Some(&Json::Object(object(r#"{"caching_groups": null}"#)))
    );
}

#[test]
fn settings_timeout_accepts_numbers_and_strings() {
    let numeric = parse_settings(r#"{"timeout": 12.5}"#);
    assert_eq!(numeric.config.router_settings.timeout, Some(12.5_f64));
    assert_eq!(
        numeric.settings.default_litellm_params.get("timeout"),
        Some(&json("12.5"))
    );
    let textual = parse_settings(r#"{"timeout": "30"}"#);
    assert_eq!(textual.config.router_settings.timeout, Some(30.0_f64));
    assert_eq!(
        textual.settings.default_litellm_params.get("timeout"),
        Some(&Json::Text(String::from("30")))
    );
}

#[test]
fn settings_default_priority_bounds_and_environment() {
    let zero = parse_settings(r#"{"default_priority": 0}"#);
    assert_eq!(zero.settings.default_priority, Some(0_i64));
    assert_eq!(
        zero.config.sections.request_scheduler.default_priority,
        Some(0_u8)
    );
    let max = parse_settings(r#"{"default_priority": 255}"#);
    assert_eq!(max.settings.default_priority, Some(255_i64));
    assert_settings_error(r#"{"default_priority": 256}"#, "default_priority");
    let env = BTreeMap::from([(String::from("B6022_PRIORITY"), String::from("9"))]);
    let resolved = settings::parse_with_environment(
        r#"{"default_priority": "os.environ/B6022_PRIORITY"}"#,
        env,
    )
    .unwrap();
    assert_eq!(resolved.settings.default_priority, Some(9_i64));
    assert_eq!(
        resolved
            .parts
            .environment
            .get("B6022_PRIORITY")
            .map(String::as_str),
        Some("9")
    );
    assert_eq!(
        resolved
            .environment
            .get("B6022_PRIORITY")
            .map(String::as_str),
        Some("9")
    );
    assert_settings_error(
        r#"{"default_priority": "os.environ/B6022_MISSING"}"#,
        "B6022_MISSING",
    );
}

#[test]
fn settings_parse_reads_process_environment() {
    temp_env::with_var("B6022_PROCESS_PRIORITY", Some("11"), || {
        let config = settings::parse_with_environment(
            r#"{"default_priority": "os.environ/B6022_PROCESS_PRIORITY"}"#,
            process_environment(),
        )
        .unwrap();
        assert_eq!(config.settings.default_priority, Some(11_i64));
        assert_eq!(
            config
                .environment
                .get("B6022_PROCESS_PRIORITY")
                .map(String::as_str),
            Some("11")
        );
    });
}

#[test]
fn settings_retry_policy_reads_every_named_field() {
    let config = parse_settings(
        r#"{
            "retry_policy": {
                "BadRequestErrorRetries": 1,
                "AuthenticationErrorRetries": 2,
                "TimeoutErrorRetries": 3,
                "RateLimitErrorRetries": 4,
                "ContentPolicyViolationErrorRetries": 5,
                "InternalServerErrorRetries": 6,
                "ServiceUnavailableErrorRetries": 7,
                "NotFoundErrorRetries": 8,
                "DefaultRetries": 9
            }
        }"#,
    );
    assert_eq!(
        config.retry_policy,
        Some(RetryPolicy {
            bad_request: Some(1_i64),
            authentication: Some(2_i64),
            timeout: Some(3_i64),
            rate_limit: Some(4_i64),
            content_policy: Some(5_i64),
            internal_server: Some(6_i64),
            service_unavailable: Some(7_i64),
            not_found: Some(8_i64),
            fallback: Some(9_i64),
        })
    );
}

#[test]
fn settings_retry_policy_rejects_unknown_keys_by_path() {
    assert_settings_errors(&[
        (
            r#"{"retry_policy": {"RateLimitErrorRetry": 2}}"#,
            "retry_policy.RateLimitErrorRetry",
        ),
        (
            r#"{"retry_policy": {"DefaultRetries": 0, "UnknownErrorRetries": null}}"#,
            "retry_policy.UnknownErrorRetries",
        ),
    ]);
}

#[test]
fn settings_retry_policy_distinguishes_null_and_zero() {
    let config =
        parse_settings(r#"{"retry_policy": {"DefaultRetries": 0, "RateLimitErrorRetries": null}}"#);
    let policy = config.retry_policy.unwrap();
    assert_eq!(policy.fallback, Some(0_i64));
    assert_eq!(policy.rate_limit, None);
    let empty = parse_settings(r#"{"retry_policy": {}}"#);
    assert_eq!(empty.retry_policy, Some(RetryPolicy::default()));
}

#[test]
fn settings_retry_policy_rejects_non_integers() {
    assert_settings_errors(&[
        (
            r#"{"retry_policy": {"TimeoutErrorRetries": "2"}}"#,
            "retry_policy.TimeoutErrorRetries",
        ),
        (
            r#"{"retry_policy": {"BadRequestErrorRetries": 1.5}}"#,
            "retry_policy.BadRequestErrorRetries",
        ),
        (
            r#"{"retry_policy": {"DefaultRetries": false}}"#,
            "retry_policy.DefaultRetries",
        ),
        (
            r#"{"retry_policy": {"RateLimitErrorRetries": {}}}"#,
            "retry_policy.RateLimitErrorRetries",
        ),
        (
            r#"{"retry_policy": {"NotFoundErrorRetries": []}}"#,
            "retry_policy.NotFoundErrorRetries",
        ),
    ]);
}

#[test]
fn settings_ptu_ids() {
    use betterlite_router::catalog_updates::entries::deployment_inputs;
    let settings = r#"{"generated_ids":[null,"","second","python-hash",null],"model_list":[
        {"model_name":"unused","litellm_params":{"model":"gpt-4o","organization":[]},
         "model_info":{"ptu_count":1}},
        {"model_name":"split","litellm_params":{"model":"gpt-4o","organization":[null,"west"]},
         "model_info":{"id":null,"ptu_count":1}},
        {"model_name":"chat","litellm_params":{"model":"openai/gpt-4o"},
         "model_info":{"supported_environments":["development"]}},
        {"model_name":"chat","litellm_params":{"model":"openai/gpt-4o"},
         "model_info":{"id":"python-hash","supported_environments":["production"],
                       "ptu_count":1,"cost_per_ptu_per_hour":4,"team_id":"tenant",
                       "ptu_effective_from":"2025-01-01T00:00:00Z"}}]}"#;
    let env = BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]);
    let sdk = settings::parse_with_environment(settings, env).unwrap();
    assert_eq!(sdk.parts.entries.len(), 4);
    let inputs = deployment_inputs(&sdk.parts.entries, &sdk.parts.generated_ids);
    let [first, second, dev, prod] = inputs.as_slice() else {
        panic!("expected both organizations and both environments");
    };
    assert_eq!(first.model_info.get("id"), Some(&Json::Text(String::new())));
    assert_eq!(first.litellm_params["organization"], Json::Null);
    assert_eq!(second.model_info.get("id"), Some(&json(r#""second""#)));
    assert_eq!(second.litellm_params["organization"], json(r#""west""#));
    assert_eq!((&first.declared_id, &second.declared_id), (&None, &None));
    assert_eq!(dev.model_info.get("id"), Some(&json(r#""python-hash""#)));
    assert_eq!(prod.model_info.get("id"), dev.model_info.get("id"));
    assert_eq!(dev.declared_id, None);
    assert_eq!(prod.declared_id.as_deref(), Some("python-hash"));
    assert!(inputs.iter().all(|input| input.duplicate_ids.is_empty()));
    assert!(dev.model_info.contains_key("supported_environments"));
    assert!(!prod.model_info.contains_key("supported_environments"));
}

#[test]
fn settings_generated_id_shape() {
    let row = r#""model_list":[{"model_name":"m","litellm_params":{}}]"#;
    let invalid = format!(r#"{{{row},"generated_ids":[1]}}"#);
    let missing = format!(r#"{{{row},"generated_ids":[]}}"#);
    let expected = "one string or null per native model_list entry";
    assert_field_errors(&[
        (r#"{"generated_ids":false}"#, "generated_ids", "a list"),
        (&invalid, "generated_ids", expected),
        (r#"{"generated_ids":["extra"]}"#, "generated_ids", expected),
        (&missing, "generated_ids", expected),
    ]);
}

#[test]
fn settings_model_list_preserves_raw_and_sanitizes_config() {
    let config = parse_settings(
        r#"{
            "model_list": [
                {
                    "model_name": "gpt-group",
                    "litellm_params": {"model": "openai/gpt-4o", "api_base": "https://example.test", "rpm": 10},
                    "model_info": {"id": "dep-1"},
                    "tag": "first"
                },
                {"model_name": "claude-group", "litellm_params": {"model": "anthropic/claude"}}
            ]
        }"#,
    );
    assert_eq!(config.parts.entries.len(), 2);
    assert!(config.parts.generated_ids.is_empty());
    assert_eq!(
        config.parts.entries[0].model_info.get("id"),
        Some(&Json::Text(String::from("dep-1")))
    );
    assert_eq!(
        config.parts.entries[0].litellm_params.get("rpm"),
        Some(&number(10))
    );
    assert_eq!(
        config.parts.entries[0].litellm_params.get("api_base"),
        Some(&Json::Text(String::from("https://example.test")))
    );
    assert!(config.parts.entries[1].extra.is_empty());
    assert!(config.parts.entries[1].model_info.is_empty());
    assert_sanitized_models(&config);
}

fn assert_sanitized_models(config: &RouterConfig) {
    assert_eq!(config.config.model_list.len(), 2);
    let first = &config.config.model_list[0];
    assert_eq!(first.model_name, "gpt-group");
    assert_eq!(first.litellm_params.model.as_deref(), Some("openai/gpt-4o"));
    assert!(first.litellm_params.api_base.is_none());
    assert!(first.model_info.id.is_none());
    let second = &config.config.model_list[1];
    assert_eq!(second.model_name, "claude-group");
    assert_eq!(
        second.litellm_params.model.as_deref(),
        Some("anthropic/claude")
    );
}

#[test]
fn settings_model_list_missing_model_stays_raw() {
    let config = parse_settings(
        r#"{
            "model_list": [
                {"model_name": "no-model", "litellm_params": {"rpm": 5}, "model_info": null},
                {"model_name": "null-model", "litellm_params": {"model": null}}
            ]
        }"#,
    );
    assert_eq!(config.config.model_list.len(), 2);
    assert!(config.config.model_list[0].litellm_params.model.is_none());
    assert!(config.config.model_list[1].litellm_params.model.is_none());
    assert_eq!(
        config.parts.entries[0].litellm_params.get("rpm"),
        Some(&number(5))
    );
    assert!(config.parts.entries[0].model_info.is_empty());
    assert_eq!(
        config.parts.entries[1].litellm_params.get("model"),
        Some(&Json::Null)
    );
}

#[test]
fn settings_sanitized_entries_keep_only_non_null_models() {
    let with_model = ModelEntry {
        model_name: String::from("named"),
        litellm_params: object(
            r#"{"model": "provider/model", "api_base": "https://example.test"}"#,
        ),
        model_info: object(r#"{"id": "dep-1"}"#),
        extra: object(r#"{"tag": "first"}"#),
    };
    assert_eq!(
        sanitized_entry(&with_model),
        json(r#"{"model_name": "named", "litellm_params": {"model": "provider/model"}}"#)
    );

    let with_null_model = ModelEntry {
        model_name: String::from("null-model"),
        litellm_params: object(r#"{"model": null}"#),
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    };
    assert_eq!(
        sanitized_entry(&with_null_model),
        json(r#"{"model_name": "null-model", "litellm_params": {}}"#)
    );
}

#[test]
fn settings_present_ignores_absent_and_null_but_keeps_false() {
    let fields = object(r#"{"absent": null, "explicit_false": false}"#);
    assert!(present(&fields, "missing").is_none());
    assert!(present(&fields, "absent").is_none());
    assert_eq!(present(&fields, "explicit_false"), Some(&Json::Bool(false)));
}

#[test]
fn settings_timeout_validates_before_applying_call_defaults() {
    assert_eq!(
        field_error(r#"{"timeout": false, "default_litellm_params": {"timeout": 9}}"#),
        ("timeout", "a number or a string")
    );
}

#[test]
fn settings_timeout_rejects_non_finite_seconds_by_name() {
    assert_eq!(
        field_error(r#"{"timeout": 1e1000}"#),
        ("timeout", "a number or a string")
    );
}

#[test]
fn settings_cooldown_options_reach_the_decision_policy() {
    let parsed = parse_settings(
        r#"{
        "disable_cooldowns": true,
        "allowed_fails": 2,
        "litellm_allowed_fails": 7,
        "cooldown_time": 60,
        "allowed_fails_policy": {
            "BadRequestErrorAllowedFails": 0,
            "ContentPolicyViolationErrorAllowedFails": 1,
            "AuthenticationErrorAllowedFails": 2,
            "TimeoutErrorAllowedFails": 3,
            "RateLimitErrorAllowedFails": 4,
            "InternalServerErrorAllowedFails": 5,
            "ServiceUnavailableErrorAllowedFails": 6,
            "BadGatewayErrorAllowedFails": 7,
            "NotFoundErrorAllowedFails": 8
        }
    }"#,
    );
    let section = &parsed.config.sections.cooldown_decisions;
    assert!(section.disable_cooldowns);
    assert_eq!(section.allowed_fails, 2);
    assert_eq!(section.default_allowed_fails, 7);
    assert_eq!(section.cooldown_time.to_bits(), 60.0_f64.to_bits());
    let policy = section.allowed_fails_policy.as_ref().unwrap();
    assert_eq!(policy.bad_request, Some(0));
    assert_eq!(policy.content_policy_violation, Some(1));
    assert_eq!(policy.authentication, Some(2));
    assert_eq!(policy.timeout, Some(3));
    assert_eq!(policy.rate_limit, Some(4));
    assert_eq!(policy.internal_server, Some(5));
    assert_eq!(policy.service_unavailable, Some(6));
    assert_eq!(policy.bad_gateway, Some(7));
    assert_eq!(policy.not_found, Some(8));
}

#[test]
fn settings_global_allowed_fails_becomes_the_router_default() {
    let parsed = parse_settings(r#"{"litellm_allowed_fails":0,"disable_cooldowns":false}"#);
    let section = &parsed.config.sections.cooldown_decisions;
    assert_eq!(section.allowed_fails, 0);
    assert_eq!(section.default_allowed_fails, 0);
    assert!(!section.disable_cooldowns);
    assert_eq!(section.allowed_fails_policy, None);
}

#[test]
fn settings_null_cooldown_keys_keep_the_defaults() {
    let parsed = parse_settings(
        r#"{"disable_cooldowns":null,"allowed_fails_policy":null,"litellm_allowed_fails":null}"#,
    );
    assert_eq!(
        parsed.config.sections.cooldown_decisions,
        parse_settings("{}").config.sections.cooldown_decisions
    );
}

#[test]
fn settings_cooldown_options_reject_wrong_types_by_name() {
    assert_field_errors(&[
        (
            r#"{"disable_cooldowns":"true"}"#,
            "disable_cooldowns",
            "a boolean",
        ),
        (
            r#"{"disable_cooldowns":0}"#,
            "disable_cooldowns",
            "a boolean",
        ),
        (
            r#"{"allowed_fails_policy":[]}"#,
            "allowed_fails_policy",
            "a JSON object",
        ),
        (
            r#"{"litellm_allowed_fails":false}"#,
            "litellm_allowed_fails",
            "a number",
        ),
    ]);
    assert_unknown_setting(r#"{"disable_cooldowns":true,"other":2}"#, "other");
    assert_unknown_setting(r#"{"other":2,"disable_cooldowns":0}"#, "other");
    assert!(
        invalid_settings(r#"{"allowed_fails_policy":{"Unknown":1}}"#)
            .to_string()
            .contains("Unknown")
    );
}

struct AttemptClock;

impl WrapperClock for AttemptClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z").unwrap()
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

fn callback_assembly() -> (Assembled, RouterCaches) {
    use betterlite_router_ports::router_caches::scheduler::request_scheduler;
    use pyo3_async_runtimes::tokio::get_runtime;

    use crate::responses::tool_calls::NativeToolCalls;
    use crate::router_call::assembly::{AssemblyInput, assemble};

    let parsed = parse_settings(
        r#"{"model_list":[
            {"model_name":"g","litellm_params":{"model":"openai/gpt-4o","tpm":100},"model_info":{"id":"first","cooldown_time":19}},
            {"model_name":"g","litellm_params":{"model":"openai/gpt-4o-mini","tpm":100},"model_info":{"id":"second"}}
        ]}"#,
    );
    let caches = RouterCaches::new(&parsed.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let scheduler = request_scheduler(&parsed.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let assembled = assemble(AssemblyInput {
        config: parsed,
        client: outbound_client(&BTreeMap::new()).unwrap(),
        caches: caches.clone(),
        tool_calls: Arc::new(NativeToolCalls::new().unwrap()),
        scheduler,
        clock: Arc::new(AttemptClock),
        runtime: get_runtime().handle().clone(),
    })
    .unwrap();
    (assembled, caches)
}

fn native_attempt(address: SocketAddr, id: &str) -> JsonObject {
    let mut params = object(
        r#"{
        "model":"openai/gpt-4o", "api_key":"sk-test", "max_retries":0,
        "messages":[{"role":"user","content":"hello"}],
        "metadata":{"model_group":"g","deployment":"original"}
    }"#,
    );
    let stamp = JsonObject::from([("id".to_owned(), Json::Text(id.to_owned()))]);
    params.insert("model_info".to_owned(), Json::Object(stamp));
    params.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{address}/v1")),
    );
    params
}

fn native_provider() -> Serving<Vec<Request>> {
    let headers = [("content-type", "application/json")];
    let limit = reply(
        "429 Too Many Requests",
        &headers,
        r#"{"error":{"message":"rate limit reached","type":"invalid_request_error"}}"#,
    );
    let served = reply(
        "200 OK",
        &headers,
        r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"gpt-4o",
        "choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#,
    );
    serve_each(vec![limit.clone(), served.clone(), served, limit]).unwrap()
}

#[tokio::test]
async fn settings_native_targets_share_the_assembled_ports_and_observe_both_legs() {
    let (assembled, caches) = callback_assembly();
    let original = &assembled.completion.parts;
    let observed = with_callbacks(&assembled, &caches);
    let parts = &observed.parts;
    assert!(Arc::ptr_eq(&original.routing, &parts.routing));
    assert!(Arc::ptr_eq(&original.fallbacks, &parts.fallbacks));
    assert_eq!(parts.async_target.name(), original.async_target.name());
    assert_eq!(parts.sync_target.name(), original.sync_target.name());
    let server = native_provider();
    let first = native_attempt(server.address, "first");
    let second = native_attempt(server.address, "second");
    let reads = CooldownReads {
        service: caches.cooldowns,
    };
    let counters = &caches.counters;
    let now = AttemptClock.now().to_utc();
    let first_usage = usage_keys("first", "original", now);
    let second_usage = usage_keys("second", "original", now);
    let provider = &parts.async_target;
    let error = provider.call(first.clone(), None).await.unwrap_err();
    assert!(matches!(error.class, ErrorClass::RateLimit(_)));
    let cooling = reads.cooldown_list(&assembled.router);
    assert_eq!(cooling, ["first"]);
    assert_eq!(reads.min_cooldown(&cooling).to_bits(), 19.0_f64.to_bits());
    assert_eq!(counters.failures_for_minute("first"), 1);
    assert_eq!(counters.read(&first_usage.rpm), Some(1));
    provider.call(second.clone(), None).await.unwrap();
    assert_eq!(counters.successes_for_minute("second"), 1);
    assert_eq!(counters.read(&second_usage.rpm), Some(1));
    assert_eq!(counters.read(&second_usage.tpm), Some(3));
    parts.sync_target.call(first, None).await.unwrap();
    assert_eq!(counters.successes_for_minute("first"), 1);
    assert_eq!(counters.read(&first_usage.rpm), Some(1));
    assert_eq!(counters.read(&first_usage.tpm), None);
    parts.sync_target.call(second, None).await.unwrap_err();
    assert_eq!(counters.failures_for_minute("second"), 1);
    assert_eq!(counters.read(&second_usage.rpm), Some(1));
    assert_eq!(reads.cooling(&["second".to_owned()]).await, ["second"]);
    assert_eq!(server.finish().unwrap().len(), 4);
}
