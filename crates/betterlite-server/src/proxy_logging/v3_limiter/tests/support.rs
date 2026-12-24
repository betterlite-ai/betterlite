use super::*;

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

struct NoPorts;

pub(super) struct MinuteFailures(pub(super) i64);

#[async_trait::async_trait]
impl DeploymentHealthSource for MinuteFailures {
    async fn deployments_for_model(
        &self,
        model: &str,
    ) -> Result<Option<Vec<DeploymentRef>>, DeploymentHealthError> {
        assert_eq!(model, "model-a");
        Ok(Some(vec![DeploymentRef {
            id: Some("deployment-a".to_owned()),
        }]))
    }

    async fn failures_this_minute(
        &self,
        deployment_id: &str,
    ) -> Result<i64, DeploymentHealthError> {
        assert_eq!(deployment_id, "deployment-a");
        Ok(self.0)
    }
}

impl AgentPolicyRegistry for NoPorts {
    fn agent_by_id(&self, _agent_id: &str) -> Option<AgentResponse> {
        None
    }
}

#[async_trait::async_trait]
impl DeploymentHealthSource for NoPorts {
    async fn deployments_for_model(
        &self,
        _model: &str,
    ) -> Result<Option<Vec<DeploymentRef>>, DeploymentHealthError> {
        Ok(None)
    }

    async fn failures_this_minute(
        &self,
        _deployment_id: &str,
    ) -> Result<i64, DeploymentHealthError> {
        Ok(0)
    }
}

#[async_trait::async_trait]
impl TagRateLimitResolver for NoPorts {
    async fn resolve(&self, _tag_names: &[String]) -> BTreeMap<String, TagRateLimit> {
        BTreeMap::new()
    }
}

impl GenAiTranslation for NoPorts {
    fn translate_generate_content(
        &self,
        _request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        None
    }
}

impl ResponsesInput for NoPorts {
    fn transform_responses_api_input(&self, _request: &ResponsesInputRequest<'_>) -> Vec<Json> {
        Vec::new()
    }
}

#[async_trait::async_trait]
impl InputTokenCounter for NoPorts {
    async fn count_tokens(&self, _request: &TokenCounterRequest<'_>) -> Option<i64> {
        None
    }
}

impl ProviderResolution for NoPorts {
    fn resolve(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        Err(ResolutionError::MissingProvider {
            model: model.to_owned(),
        })
    }
}

impl ModelGroupResolver for NoPorts {
    fn resolve(&self, _model: &str) -> Option<String> {
        None
    }
}

struct GroupResolver;

impl ModelGroupResolver for GroupResolver {
    fn resolve(&self, model: &str) -> Option<String> {
        (model == "model-a").then(|| "group-a".to_owned())
    }
}

pub(super) struct StaticScript {
    pub(super) reply: ScriptReply,
}

#[async_trait::async_trait]
impl CounterScript for StaticScript {
    fn source(&self) -> &'static str {
        "static test script"
    }

    async fn run(
        &self,
        _keys: &[String],
        _args: &[RedisScalar],
    ) -> Result<ScriptReply, RedisCountersError> {
        Ok(self.reply.clone())
    }
}

pub(super) fn dual(redis: Option<Arc<RedisCache>>) -> Arc<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(1_024_i64, Arc::new(|| 0.0_f64)).unwrap();
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: 1_000,
        redis_delete_chunk_size: 1_000,
    };
    Arc::new(DualCache::new(Arc::new(memory), redis, settings))
}

pub(super) async fn redis_cache(fixture: &RedisFixture) -> Arc<RedisCache> {
    let url = serde_json::to_string(fixture.as_ref()).unwrap();
    let overrides: RedisOverrides = serde_json::from_str(&format!(r#"{{"url":{url}}}"#)).unwrap();
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoHooks),
        gate: Arc::new(OpenGate),
    };
    Arc::new(connect(options, &BTreeMap::new()).await.unwrap())
}

pub(super) async fn raw_connection(fixture: &RedisFixture) -> MultiplexedConnection {
    Client::open(fixture.as_ref())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

pub(super) async fn raw_get(connection: &mut MultiplexedConnection, key: &str) -> Option<String> {
    cmd("GET")
        .arg(key)
        .query_async::<Option<String>>(connection)
        .await
        .unwrap()
}

pub(super) async fn raw_set(connection: &mut MultiplexedConnection, key: &str, value: &str) {
    cmd("SET")
        .arg(key)
        .arg(value)
        .query_async::<()>(connection)
        .await
        .unwrap();
}

pub(super) async fn raw_ttl(connection: &mut MultiplexedConnection, key: &str) -> i64 {
    cmd("TTL").arg(key).query_async(connection).await.unwrap()
}

pub(super) fn hook_ports() -> HookPorts {
    HookPorts {
        agents: Arc::new(NoPorts),
        health: Arc::new(NoPorts),
        tags: Arc::new(NoPorts),
        translation: Arc::new(NoPorts),
        responses: Arc::new(NoPorts),
        input_tokens: Arc::new(NoPorts),
        native: Arc::new(NoPorts),
        router: None,
        model_groups: Arc::new(NoPorts),
    }
}

pub(super) fn inputs(settings: Settings, cache: Arc<DualCache<LocalMemoryOps>>) -> V3LimiterInputs {
    V3LimiterInputs {
        settings,
        health_settings: dynamic_rate_limit_health::Settings::default(),
        usage_cache: cache,
        tasks: Arc::new(TaskTracker::new()),
        ports: hook_ports(),
    }
}

pub(super) fn tuned_inputs(cache: Arc<DualCache<LocalMemoryOps>>) -> V3LimiterInputs {
    let settings = Settings {
        fail_closed: true,
        window_size: 123_i64,
        tpm_reservation_enabled: false,
    };
    let mut ports = hook_ports();
    ports.model_groups = Arc::new(GroupResolver);
    V3LimiterInputs {
        settings,
        health_settings: dynamic_rate_limit_health::Settings::default(),
        usage_cache: cache,
        tasks: Arc::new(TaskTracker::new()),
        ports,
    }
}

pub(super) fn token_scope() -> BatchEnqueuedTokenScope {
    BatchEnqueuedTokenScope {
        key: ScopeKey::ApiKey,
        value: "k1".to_owned(),
        limit: 100_i64,
    }
}

pub(super) fn make_grant(
    tokens: i64,
    scopes: Vec<BatchEnqueuedTokenScope>,
    backend: ReservationBackend,
    owner: &str,
) -> BatchEnqueuedTokenReservation {
    BatchEnqueuedTokenReservation {
        tokens,
        scopes,
        backend,
        owner: owner.to_owned(),
        reserved_at_monotonic: 0.0_f64,
    }
}

pub(super) fn single_scope() -> Vec<BatchEnqueuedTokenScope> {
    vec![token_scope()]
}

pub(super) fn memory_grant(tokens: i64, owner: &str) -> BatchEnqueuedTokenReservation {
    make_grant(tokens, single_scope(), ReservationBackend::Memory, owner)
}

pub(super) fn memory_record(tokens: i64, owner: &str) -> ReservationRecord {
    ReservationRecord::from(&memory_grant(tokens, owner))
}

pub(super) fn counter_json(value: i64) -> Json {
    Json::Number(Number::from(value))
}

pub(super) fn seed_local(cache: &Arc<DualCache<LocalMemoryOps>>, key: &str, value: &Json) {
    let options = CacheOptions {
        ttl: Some(600.0_f64),
        local_only: true,
        refresh_ttl: false,
    };
    cache.set_cache(key, value, options);
}

pub(super) fn local_batch_store(
    cache: Arc<DualCache<LocalMemoryOps>>,
    owner: &str,
) -> Arc<dyn BatchEnqueuedTokenStore> {
    let started = Instant::now();
    let monotonic: Monotonic = Arc::new(move || started.elapsed().as_secs_f64());
    let service: EnqueuedTokenRefund<BatchScripts, UsageLocalStore> = EnqueuedTokenRefund {
        clock: monotonic,
        scripts: None,
        store: Arc::new(StdMutex::new(UsageLocalStore { cache })),
        owner: owner.to_owned(),
        settings: BatchEnqueuedTokenSettings::default(),
        limits: ApiLimits::default(),
    };
    let store: Arc<dyn BatchEnqueuedTokenStore> = Arc::new(UsageBatchTokenStore { service });
    store
}

pub(super) fn assert_source(script: Option<&Arc<dyn CounterScript>>, expected: &str) {
    let registered = script.unwrap();
    assert_eq!(registered.source(), expected);
}

pub(super) fn assert_script_set_none(scripts: &ScriptSet) {
    assert!(scripts.rate_limiter.is_none());
    assert!(scripts.counter_read.is_none());
    assert!(scripts.token_increment.is_none());
    assert!(scripts.check_increment.is_none());
    assert!(scripts.guarded_token.is_none());
    assert!(scripts.acquire.is_none());
    assert!(scripts.release.is_none());
    assert!(scripts.count.is_none());
    assert!(scripts.batch_save.is_none());
    assert!(scripts.batch_pop.is_none());
    assert!(scripts.batch_refund.is_none());
    assert!(scripts.batch_reserve.is_none());
    assert!(scripts.batch_scripts().is_none());
}

pub(super) fn assert_limiter_without_redis(limiter: &V3Limiter, settings: Settings) {
    let assembly = &limiter.hook.assembly;
    let closed = FailClosedPolicy {
        enabled: settings.fail_closed,
    };
    assert_eq!(assembly.settings, settings);
    assert_eq!(assembly.admission.window_size, settings.window_size);
    assert_eq!(assembly.fail_closed, closed);
    assert!(assembly.batch_limiter().is_some());
    assert_eq!(assembly.gauges.fail_closed, closed);
    assert_eq!(assembly.admission.fail_closed, closed);
    assert_eq!(assembly.windows.cache.redis_cache_kind(), None);
}

pub(super) fn assert_window_scripts_absent(limiter: &V3Limiter) {
    let windows = &limiter.hook.assembly.windows;
    assert!(windows.rate_limiter_script.is_none());
    assert!(windows.counter_read_script.is_none());
    assert!(windows.request_batch.is_none());
}

pub(super) fn assert_gauge_scripts_absent(limiter: &V3Limiter) {
    let gauges = &limiter.hook.assembly.gauges;
    assert!(gauges.acquire_script.is_none());
    assert!(gauges.release_script.is_none());
    assert!(gauges.count_script.is_none());
    assert!(gauges.release_batch.is_none());
}

pub(super) fn assert_adjust_scripts_absent(limiter: &V3Limiter) {
    let adjustments = &limiter.hook.assembly.adjustments;
    assert!(limiter.hook.assembly.check_and_increment_script.is_none());
    assert!(limiter.hook.assembly.admission.refund_script.is_none());
    assert!(adjustments.token_increment_script.is_none());
    assert!(adjustments.guarded_token_script.is_none());
    assert!(adjustments.post_call_batch.is_none());
}

pub(super) fn assert_limiter_settings(limiter: &V3Limiter) {
    let assembly = &limiter.hook.assembly;
    assert_eq!(assembly.settings.window_size, 123_i64);
    assert!(assembly.settings.fail_closed);
    assert!(!assembly.settings.tpm_reservation_enabled);
    assert_eq!(assembly.admission.window_size, 123_i64);
    let closed = FailClosedPolicy { enabled: true };
    assert_eq!(assembly.fail_closed, closed);
    assert_eq!(assembly.gauges.fail_closed, closed);
    assert_eq!(assembly.admission.fail_closed, closed);
    assert_eq!(limiter.hook.error_threshold_per_minute, 1_i64);
}

pub(super) fn assert_model_group_resolver(limiter: &V3Limiter) {
    let group = Some("group-a".to_owned());
    assert_eq!(limiter.hook.model_groups.resolve("model-a"), group);
    assert_eq!(limiter.hook.assembly.model_groups.resolve("model-a"), group);
    assert_eq!(limiter.hook.model_groups.resolve("other"), None);
}

pub(super) fn assert_shared_window_arcs(limiter: &V3Limiter) {
    let assembly = &limiter.hook.assembly;
    assert!(Arc::ptr_eq(&assembly.clock, &assembly.gauges.clock));
    assert!(Arc::ptr_eq(&assembly.clock, &assembly.admission.clock));
    assert!(Arc::ptr_eq(&assembly.windows, &assembly.admission.windows));
    assert!(Arc::ptr_eq(
        &assembly.windows,
        &assembly.adjustments.windows
    ));
    assert!(Arc::ptr_eq(&assembly.gauges, &assembly.admission.gauges));
    assert!(Arc::ptr_eq(
        &assembly.windows.cache,
        &assembly.adjustments.windows.cache
    ));
}

pub(super) fn assert_clock_time_bounds(clock: &Arc<dyn LimiterClock>) {
    let before = SystemTime::now();
    let reported = clock.current_time();
    let after = SystemTime::now();
    assert!(reported >= before);
    assert!(reported <= after);
}

pub(super) fn assert_shared(
    left: Option<&Arc<dyn CounterScript>>,
    right: Option<&Arc<dyn CounterScript>>,
) {
    let left_script = left.unwrap();
    let right_script = right.unwrap();
    assert!(Arc::ptr_eq(left_script, right_script));
}

pub(super) async fn check_gauge_value(
    cache: &Arc<dyn GaugeCache>,
    key: &str,
    value: CacheCounterValue,
) {
    let gauge = GaugeCacheValue::Counter(value);
    let ttl = Duration::from_secs(60);
    cache.set(key, gauge.clone(), ttl, true).await;
    assert_eq!(cache.get(key, true).await, Some(gauge.clone()));
    assert_eq!(cache.get(key, false).await, Some(gauge));
}

pub(super) async fn check_counter_values(cache: &Arc<dyn CounterCache>) {
    let values = [
        ("counter-float", CacheCounterValue::Float(1.5_f64)),
        ("counter-text", CacheCounterValue::Text("abc".to_owned())),
        ("counter-bytes", CacheCounterValue::Bytes(vec![3_u8, 4_u8])),
    ];
    for (key, value) in values {
        cache.set_cache(key, value.clone(), 60_i64, true).await;
        assert_eq!(cache.get_cache(key, true).await, Some(value.clone()));
        assert_eq!(cache.get_cache(key, false).await, Some(value));
    }
}

pub(super) fn check_reply_conversion() {
    let cases = [
        (Value::Nil, ScriptReply::Nil),
        (Value::Int(3_i64), ScriptReply::Int(3_i64)),
        (
            Value::BulkString(b"hello".to_vec()),
            ScriptReply::Text("hello".to_owned()),
        ),
        (
            Value::BulkString(vec![0xff_u8]),
            ScriptReply::Bytes(vec![0xff_u8]),
        ),
        (
            Value::SimpleString("OK".to_owned()),
            ScriptReply::Text("OK".to_owned()),
        ),
        (Value::Okay, ScriptReply::Text("OK".to_owned())),
        (Value::Double(1.5_f64), ScriptReply::Float(1.5_f64)),
        (Value::Boolean(true), ScriptReply::Int(1_i64)),
        (Value::Boolean(false), ScriptReply::Int(0_i64)),
        (
            Value::Array(vec![Value::Int(2_i64), Value::Nil]),
            ScriptReply::Array(vec![ScriptReply::Int(2_i64), ScriptReply::Nil]),
        ),
    ];
    for (value, expected) in cases {
        assert_eq!(reply_to_script(value).unwrap(), expected);
    }
    let error = reply_to_script(Value::Map(Vec::new())).unwrap_err();
    assert!(matches!(
        error,
        RedisCountersError::UnexpectedReply {
            operation: "counter script"
        }
    ));
}

pub(super) fn assert_bad_reserve(reply: ScriptReply) {
    let error = reserve_reply(reply).unwrap_err();
    assert!(matches!(
        error,
        RedisCountersError::UnexpectedReply {
            operation: "batch reserve"
        }
    ));
}
