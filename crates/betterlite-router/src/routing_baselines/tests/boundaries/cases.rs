use super::*;

pub(super) async fn tie_larger_name() {
    let mut registry = registry();
    registry.model_cost.insert(
        "alpha-id".to_owned(),
        Json::Object(object(
            r#"{"input_cost_per_token": 0.000005, "output_cost_per_token": 0.000025,
                "cache_read_input_token_cost": 0.0000005,
                "cache_creation_input_token_cost": 0.00000625}"#,
        )),
    );
    let deployments = vec![
        spec(
            "alpha",
            r#"{"model": "anthropic/claude-haiku-4-5"}"#,
            r#"{"id": "alpha-id"}"#,
        ),
        spec(
            "zeta",
            r#"{"model": "anthropic/claude-opus-5"}"#,
            r#"{"id": "zeta-id"}"#,
        ),
    ];
    let picked = resolve(registry, &deployments, &["alpha", "zeta"]).await;
    assert_eq!(
        picked,
        Some(Baseline {
            model: "anthropic/claude-opus-5".to_owned(),
            deployment_id: Some("zeta-id".to_owned()),
        })
    );
}

pub(super) async fn tie_larger_deployment() {
    let deployments = vec![
        spec(
            "opus",
            r#"{"model": "anthropic/claude-opus-5"}"#,
            r#"{"id": "alpha-id"}"#,
        ),
        spec(
            "opus",
            r#"{"model": "anthropic/claude-opus-5"}"#,
            r#"{"id": "zeta-id"}"#,
        ),
    ];
    let picked = resolve(registry(), &deployments, &["opus"]).await;
    assert_eq!(
        picked.map(|found| found.deployment_id),
        Some(Some("zeta-id".to_owned()))
    );
}

pub(super) async fn tie_missing_deployment() {
    let deployments = vec![spec(
        "opus",
        r#"{"model": "anthropic/claude-opus-5"}"#,
        r#"{"id": "opus-id"}"#,
    )];
    let picked = resolve(
        registry(),
        &deployments,
        &["anthropic/claude-opus-5", "opus"],
    )
    .await;
    assert_eq!(
        picked,
        Some(Baseline {
            model: "anthropic/claude-opus-5".to_owned(),
            deployment_id: Some("opus-id".to_owned()),
        })
    );
}

pub(super) fn hardest_tier_skips_empty() {
    let mut pools = BTreeMap::new();
    pools.insert("COMPLEX".to_owned(), TierPool::Pool(Vec::new()));
    pools.insert(
        "MEDIUM".to_owned(),
        TierPool::Pool(vec![TierModelEntry {
            model_name: "sonnet".to_owned(),
            params: IndexMap::new(),
        }]),
    );
    let set = TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    };
    assert_eq!(hardest_tier_models(&set), vec!["sonnet".to_owned()]);
    assert!(
        hardest_tier_models(&TierSet {
            pools: BTreeMap::new(),
            ..set
        })
        .is_empty()
    );
}

pub(super) async fn recipient_url() {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    let url = Url::parse("https://example.test/v1/messages").expect("the url parses");
    let headers = headers();
    let usage = usage(CACHED_USAGE);
    collector
        .finalize(
            &mut log,
            &event(
                WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            ),
        )
        .await;
    let observed = log.observation.expect("the request publishes");
    assert_eq!(observed.observation.outcome, Outcome::Uncertain);
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("unsupported_baseline_recipient")
    );
}

pub(super) async fn recipient_key() {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    let url = Url::parse(MESSAGES_URL).expect("the url parses");
    let mut headers = headers();
    headers.insert("x-api-key", http::HeaderValue::from_static("another-key"));
    let usage = usage(CACHED_USAGE);
    collector
        .finalize(
            &mut log,
            &event(
                WireRequest {
                    headers: &headers,
                    url: &url,
                },
                &usage,
                BODY,
            ),
        )
        .await;
    let observed = log.observation.expect("the request publishes");
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("unsupported_baseline_recipient")
    );
}

pub(super) async fn body_not_object() {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    finish(&collector, &mut log, FinishReply::Ok, "[1, 2]", "baseline").await;
    let observed = log.observation.expect("the attempt publishes");
    assert_eq!(observed.observation.outcome, Outcome::Uncertain);
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("observation_unavailable")
    );
    let (invalidated_collector, mut invalidated_log) = attached(ScriptedCounter::fixed(5000)).await;
    invalidated_collector.invalidate(&mut invalidated_log, "canceled_by_client");
    finish(
        &invalidated_collector,
        &mut invalidated_log,
        FinishReply::Ok,
        "[1, 2]",
        "baseline",
    )
    .await;
    let canceled = invalidated_log.observation.expect("the attempt publishes");
    assert_eq!(canceled.observation.outcome, Outcome::Uncertain);
    assert_eq!(
        canceled.observation.reason.as_deref(),
        Some("canceled_by_client")
    );
    let (failed_collector, mut failed_log) = attached(ScriptedCounter::fixed(5000)).await;
    finish(
        &failed_collector,
        &mut failed_log,
        FinishReply::Failed,
        "[1, 2]",
        "baseline",
    )
    .await;
    let incomplete = failed_log.observation.expect("the attempt publishes");
    assert_eq!(incomplete.observation.outcome, Outcome::Uncertain);
    assert_eq!(
        incomplete.observation.reason.as_deref(),
        Some("incomplete_response")
    );
}

pub(super) async fn two_breakpoints() {
    let (collector, mut log) =
        attached(ScriptedCounter::new([Some(6000), Some(5000), Some(5000)])).await;
    finish(
        &collector,
        &mut log,
        FinishReply::Ok,
        TWO_PREFIXES,
        "baseline",
    )
    .await;
    let observed = log.observation.expect("the request publishes");
    let plan = observed.observation.plan.expect("both prefixes count");
    assert_eq!(plan.total_tokens, 6000);
    assert_eq!(plan.breakpoints.len(), 2);
    assert_eq!(plan.breakpoints[0].prefix_tokens, 5000);
}

pub(super) async fn api_key_scope() {
    let collector = collector(
        TestClock::at(100.0),
        Router::default(),
        ScriptedCounter::fixed(5000),
    );
    let first = target();
    let second = NativePredictionTarget {
        model: first.model.clone(),
        api_key: SecretString::from("another-key"),
        api_base: first.api_base.clone(),
    };
    let body = json(r#"{"a": 1}"#);
    assert_eq!(collector.count(&first, &body).await, Some(5000));
    assert_eq!(collector.count(&second, &body).await, Some(5000));
    assert_eq!(collector.counts_len(), 2);
}

pub(super) async fn expired_counts_are_pruned() {
    let clock = TestClock::at(100.0);
    let collector = collector(
        clock.clone(),
        Router::default(),
        ScriptedCounter::new([Some(5000), Some(7000)]),
    );
    let target = target();
    let first = json(r#"{"a": 1}"#);
    assert_eq!(collector.count(&target, &first).await, Some(5000));
    clock.set(3700.0);
    let second = json(r#"{"a": 2}"#);
    assert_eq!(collector.count(&target, &second).await, Some(7000));
    assert_eq!(collector.counts_len(), 1);
}

pub(super) async fn implicit_cache_details() {
    assert_eq!(
        implicit_reason(r#"{"cached_tokens": 100, "cache_creation_tokens": 0}"#)
            .await
            .as_deref(),
        Some("implicit_cache_without_breakpoints")
    );
}

pub(super) async fn invalidated_stays_uncertain() {
    let (collector, mut log) = attached(ScriptedCounter::fixed(5000)).await;
    collector.invalidate(&mut log, "canceled_by_client");
    finish(&collector, &mut log, FinishReply::Ok, BODY, "baseline").await;
    let observed = log.observation.expect("the attempt publishes");
    assert_eq!(observed.observation.outcome, Outcome::Uncertain);
    assert_eq!(
        observed.observation.reason.as_deref(),
        Some("canceled_by_client")
    );
}

pub(super) fn empty_base_model_falls_back() {
    let deployments = vec![spec(
        "group",
        r#"{"model": "anthropic/claude-opus-5"}"#,
        r#"{"id": "deployment", "base_model": ""}"#,
    )];
    let world = World::new();
    assert_eq!(
        models_in(&deployments, "group", &world.resolution()),
        vec![Baseline {
            model: "anthropic/claude-opus-5".to_owned(),
            deployment_id: Some("deployment".to_owned()),
        }]
    );
}

pub(super) async fn base_model_pricing() {
    let world = World::new();
    let resolution = world.resolution();
    alias_model_pricing(&resolution).await;
    empty_base_model_ignores_lookup(&resolution).await;
}

pub(super) async fn alias_model_pricing(resolution: &ResolutionContext<'_>) {
    let mut alias = registry();
    alias.model_cost.insert(
        "alias-deployment".to_owned(),
        Json::Object(object(
            r#"{"base_model": "claude-opus-5", "input_cost_per_token": 0.001}"#,
        )),
    );
    let merged = deployment_model_info(
        Some("alias-deployment"),
        "anthropic/claude-alias-5",
        &mut alias,
        &CostMapInfo,
        resolution,
    )
    .await
    .expect("the alias deployment resolves");
    let output = json("0.000025");
    let creation = json("0.00000625");
    assert_eq!(merged.get("output_cost_per_token"), Some(&output));
    assert_eq!(
        merged.get("cache_creation_input_token_cost"),
        Some(&creation)
    );
}

pub(super) async fn empty_base_model_ignores_lookup(resolution: &ResolutionContext<'_>) {
    let mut empty_registry = registry();
    empty_registry.model_cost.insert(
        "empty-deployment".to_owned(),
        Json::Object(object(
            r#"{"base_model": "", "input_cost_per_token": 0.001}"#,
        )),
    );
    let empty = deployment_model_info(
        Some("empty-deployment"),
        "anthropic/claude-alias-5",
        &mut empty_registry,
        &EmptyLookup,
        resolution,
    )
    .await
    .expect("the empty base deployment resolves");
    assert!(!empty.contains_key("source"));
}

pub(super) fn reference_cache_creation() {
    let info = object(
        r#"{"litellm_provider": "anthropic", "input_cost_per_token": 0, "output_cost_per_token": 0, "cache_creation_input_token_cost": 0.01}"#,
    );
    let cost = reference_cost(
        &info,
        "anthropic/claude-opus-5",
        &Prices::new(),
        &database(),
        moment(),
    );
    assert!(cost.is_some());
}

pub(super) async fn implicit_cache_creation() {
    assert_eq!(
        implicit_reason(r#"{"cached_tokens": 100, "cache_creation_tokens": 100}"#)
            .await
            .as_deref(),
        Some("implicit_cache_without_breakpoints")
    );
}

pub(super) async fn session_unicode_at_limit() {
    assert!(with_session(&"é".repeat(256)).await.context.is_some());
}

pub(super) async fn session_unicode_too_long() {
    assert!(with_session(&"é".repeat(257)).await.context.is_none());
}

pub(super) async fn count_below_timeout() {
    tokio::time::pause();
    let collector = Collector::new(
        TestClock::at(100.0),
        router_with_baseline(),
        DelayedCounter::new(Duration::from_millis(2999), 5000),
        Thinking(true),
        Minimum(1024),
    );
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    collector
        .pre_call(&mut log, &request(&route), &world.resolution())
        .await;
    finish_plain(&collector, &mut log).await;
    let observed = log.observation.expect("the request publishes");
    assert_eq!(observed.observation.outcome, Outcome::Complete);
    let plan = observed.observation.plan.expect("the plan counts");
    assert_eq!(plan.total_tokens, 5000);
    assert!(observed.observation.reason.is_none());
}

pub(super) async fn count_uses_api_base() {
    let counter = ScriptedCounter::fixed(5000);
    let mut router = router_with_baseline();
    let Some(deployment) = router.deployments.first_mut() else {
        panic!("the router has a baseline deployment");
    };
    deployment.litellm_params.insert(
        "api_base".to_owned(),
        Json::Text("https://proxy.example".to_owned()),
    );
    let collector = collector(TestClock::at(100.0), router, counter.clone());
    let mut log = BaselineLog::default();
    let world = World::new();
    let route = route();
    collector
        .pre_call(&mut log, &request(&route), &world.resolution())
        .await;
    let url = Url::parse("https://proxy.example/v1/messages").expect("the messages url parses");
    let headers = headers();
    let usage = usage(CACHED_USAGE);
    let event = event(
        WireRequest {
            headers: &headers,
            url: &url,
        },
        &usage,
        BODY,
    );
    collector.finalize(&mut log, &event).await;
    let observed = log.observation.expect("the request publishes");
    assert_api_base_used(&counter, &observed.observation);
}

pub(super) fn assert_api_base_used(counter: &ScriptedCounter, observation: &BaselineObservation) {
    assert_eq!(observation.outcome, Outcome::Complete);
    assert_eq!(
        observation.plan.expect("the plan counts").total_tokens,
        5000
    );
    let bases = counter.api_bases();
    assert!(!bases.is_empty());
    assert!(
        bases
            .iter()
            .all(|base| base.as_str() == "https://proxy.example")
    );
}

pub(super) async fn count_slots() {
    tokio::time::pause();
    let counter = BlockingCounter::new();
    let collector = Arc::new(Collector::new(
        TestClock::at(100.0),
        Router::default(),
        counter.clone(),
        Thinking(true),
        Minimum(1024),
    ));
    let tasks = spawn_counts(&collector, &target());
    assert!(counter.wait_for(8).await);
    assert_eq!(counter.entered(), 8);
    assert!(!counter.wait_for(9).await);
    counter.release(1);
    assert!(counter.wait_for(9).await);
    counter.release(8);
    let results = tasks.join_all().await;
    assert!(results.into_iter().all(|result| result == Some(1)));
}
