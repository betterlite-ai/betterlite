#![cfg(test)]
use super::response::{ChargeResult, FullPrices, prefetch_for_charge, response_cost};
use super::{Call, CostService, Policies};
use crate::server::shared_state::shared;
use crate::state::cost_service::Slot;
use async_trait::async_trait;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::cost_adjustments::{AdjustmentEntry, Settings as AdjustmentSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::full_model_metadata::TogetherLimits;
use betterlite_config::types::ProxyTrust;
use betterlite_core::cost::call_price::CustomCostPerToken;
use betterlite_core::cost::completion::args::{
    ChargeInputs, CompletionArgs as Args, ResponseParts, ToolInputs,
};
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_core::cost::completion::tool_source::ToolReads;
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::prepare::{
    BillingTokenCounter, CompletionBillingInput, ResponseView, TypedResponse,
};
use betterlite_core::cost::special::request::{
    ImageParts, LoggingView, TranscriptionDuration, VideoUsage,
};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::cost::{realtime::RealtimeBilling, special::replicate::ReplicateStamps};
use betterlite_core::routes::CallType;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
use betterlite_logging::fields::usage::{Usage, parse::usage_from_mapping};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::cost_usage::transcription::TranscriptionUsage;
use betterlite_models::decisions::Json;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::ocr_pricing::{OcrBilling, OcrResponseKind, OcrUsage};
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::source::CatalogStore;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::tool_fees::billing::BuiltInToolParams;
use betterlite_models::tool_signals::response::{OtherView, ToolBillingResponse};
use betterlite_models::usage_sum::Usage as SumUsage;
use betterlite_models::{full_model_metadata::cache::ModelInfoCache, image_cost::ImageBilling};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_tokenizer::count::error::CountError;
use chrono::DateTime;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::IntoFuture as _;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
const CATALOG: &str = r#"{"gpt-4o": {"litellm_provider": "openai", "mode": "chat", "input_cost_per_token": 0.001, "output_cost_per_token": 0.002}, "dall-e-3": {"litellm_provider": "openai", "mode": "image_generation", "input_cost_per_token": 0, "output_cost_per_token": 0, "input_cost_per_image": 0.04}, "huggingface/eu/org/model": {"litellm_provider": "huggingface", "mode": "chat", "input_cost_per_token": 0, "output_cost_per_token": 0}}"#;
const EXPLICIT_URL: &str = "https://huggingface.co/huggingface/org/model/raw/main/config.json";
const INFERRED_URL: &str = "https://huggingface.co/org/model/raw/main/config.json";
const SEARCH_URL: &str = "https://huggingface.co/huggingface/search/raw/main/config.json";
const HIDDEN_HF: &str = r#"{"custom_llm_provider":"huggingface"}"#;
const INVALID_PROVIDER: &str = r#"{"custom_llm_provider":5}"#;
const HF: Option<&str> = Some("huggingface");
const EXPLICIT_KEY: &str = "huggingface/org/model";
const INFERRED_KEY: &str = "org/model";
const SEARCH_KEY: &str = "huggingface/search";
const TOGETHER: &str = "huggingface/togethercomputer/example-7b";
const SERVED: &str = "org/served";
const REGIONAL_KEY: &str = "huggingface/eu/org/model";
type Hidden<'fields> = Option<&'fields IndexMap<String, Json>>;
fn config_url(key: &str) -> String {
    format!("https://huggingface.co/{key}/raw/main/config.json")
}
fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("the fixture is a decimal")
}
fn clock() -> SystemTime {
    UNIX_EPOCH
}
fn configured_service(
    adjustments: &AdjustmentSettings,
    client: TestClient,
    capacity: i64,
    tiers: TogetherLimits,
) -> HfService {
    let settings = LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    let catalog = ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Warn).unwrap();
    let lookup = CatalogLookup::new(CATALOG.as_bytes(), Arc::new(catalog), settings).unwrap();
    let database = TimeZoneDatabase::from_env();
    let hf = HfConfigClient {
        client,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    };
    CostService::new(lookup, adjustments, Policies::native(), database)
        .expect("the fixture catalog parses")
        .with_model_info(hf, ModelInfoCache::new(capacity), tiers)
}
struct Counter;
#[async_trait]
impl BillingTokenCounter for Counter {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Ok(3)
    }
    async fn count_text(&self, _model: &str, text: &str) -> Result<usize, CountError> {
        Ok(text.chars().count())
    }
}
const COUNTER: Counter = Counter;
#[derive(Default)]
struct Stored(Option<Decimal>);
impl CostBreakdownTarget for Stored {
    type Failure = Infallible;
    fn set_cost_breakdown(&mut self, input: &CostBreakdownInput) -> Result<(), Infallible> {
        self.0 = Some(input.total_cost);
        Ok(())
    }
}
const MAPS: &str = r#"{"prompt_tokens_details":{"google_maps_grounding_requests":1}}"#;
const CHAT_USAGE: &str = r#"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}"#;
fn chat_usage() -> Usage {
    usage_from_mapping(&hidden_fields(CHAT_USAGE)).unwrap()
}
fn realtime_record(results: Vec<IndexMap<String, Json>>) -> RealtimeBilling {
    RealtimeBilling {
        results,
        usage: SumUsage::default(),
        service_tier: None,
    }
}
fn charge_inputs<'inputs>() -> ChargeInputs<'inputs> {
    ChargeInputs {
        passthrough_image: false,
        total_time: None,
        data_residency: None,
        vertex_location: None,
        custom_cost_per_token: None,
        custom_cost_per_second: None,
        logging: LoggingView {
            model: None,
            params: None,
            timing: None,
        },
        response: ResponseParts {
            cost_response: None,
            image: ImageParts {
                response: ImageResponseView::Other,
                quality: None,
                image_count: None,
                size: None,
            },
            video_usage: None,
            transcription: TranscriptionDuration::default(),
            rerank: None,
            protocol: None,
            replicate: ReplicateStamps::default(),
            model_response: None,
        },
        ocr_billing: None,
        vector_response: None,
        search_hidden_params: None,
        server_tool_projection: None,
        tools: ToolInputs {
            response: ToolBillingResponse::Other(OtherView { usage: None }),
            params: BuiltInToolParams::default(),
            google_maps_requests: None,
        },
    }
}
fn billing_args<'view>(
    response: Option<&'view ResponseView<'view>>,
    model: &'view str,
    prov: Option<&'view str>,
    kind: Option<CallType>,
) -> Args<'view> {
    Args {
        billing: CompletionBillingInput {
            model: Some(model),
            prompt: "",
            messages: &[],
            completion: "",
            call_type: kind,
            custom_llm_provider: prov,
            region_name: None,
            router_model_id: None,
            custom_pricing: None,
            base_model: None,
            optional_params: None,
            service_tier: None,
            response,
        },
        charge: charge_inputs(),
    }
}
fn hidden_fields(text: &str) -> IndexMap<String, Json> {
    serde_json::from_str(text).expect("the fixture is an object")
}
fn header() -> IndexMap<String, Json> {
    hidden_fields(r#"{"additional_headers": {"llm_provider-x-litellm-response-cost": 0.5}}"#)
}
fn custom_tokens() -> CustomCostPerToken {
    CustomCostPerToken {
        input_cost_per_token: dec("0.01"),
        output_cost_per_token: dec("0.02"),
        cache_read_input_token_cost: None,
        cache_creation_cost: None,
    }
}
fn video_usage(duration: Option<Decimal>, reported: Option<Decimal>) -> VideoUsage<'static> {
    VideoUsage {
        duration_seconds: duration,
        video_resolution: None,
        provider_reported_cost_usd: reported,
        video_count: None,
    }
}
const WEB_SEARCH: &str = r#"{"other":{"usage":{"server_tool_use":{"web_search_requests":1}}}}"#;
static IMAGE: ImageBilling = ImageBilling {
    image_count: 1,
    size: None,
    quality: None,
    usage: None,
};
#[derive(Default)]
struct FetchLog(Mutex<Vec<String>>);
impl FetchLog {
    fn calls(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn urls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}
struct TestClient(Arc<FetchLog>, Option<Arc<Notify>>);
impl ModelInfoClient for TestClient {
    type Error = Infallible;
    async fn get(&self, request: &ModelInfoRequest) -> Result<FetchResponse, Self::Error> {
        self.0.0.lock().unwrap().push(request.url.clone());
        if let Some(release) = &self.1 {
            release.notified().await;
        }
        let body = br#"{"max_position_embeddings":4096}"#.to_vec();
        Ok(FetchResponse::new(200, Vec::new(), body))
    }
}
type HfService = CostService<ProviderFormulas, TestClient>;
fn hf_service(capacity: i64) -> (HfService, Arc<FetchLog>) {
    let log = Arc::new(FetchLog::default());
    let client = TestClient(Arc::clone(&log), None);
    let defaults = AdjustmentSettings::default();
    let service = configured_service(&defaults, client, capacity, TogetherLimits::default());
    (service, log)
}
fn hf_response<'view>(
    usage: &'view Usage,
    hidden: Hidden<'view>,
    model: &'view str,
) -> ResponseView<'view> {
    ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Chat,
        model: Some(model),
        usage: BillingUsage::Chat(usage),
        service_tier: None,
        hidden_params: hidden,
    })
}
fn hf_typed(kind: ResponseKind, usage: BillingUsage<'_>) -> ResponseView<'_> {
    ResponseView::Typed(TypedResponse {
        kind,
        model: Some(INFERRED_KEY),
        usage,
        service_tier: None,
        hidden_params: None,
    })
}
fn bill_call<'call, 'args>(args: &'call Args<'args>) -> Call<'call, 'args> {
    Call {
        args,
        counter: &COUNTER,
    }
}
fn sync_charge(service: &HfService, args: &Args<'_>) -> Decimal {
    let call = bill_call(args);
    let mut ticker = clock;
    let mut price = service.completion_cost::<Stored, _>(&call, &mut ticker, None);
    price.now_or_never().unwrap().unwrap()
}
async fn unlogged(service: &HfService, args: &Args<'_>) -> ChargeResult {
    service
        .completion_cost::<Stored, _>(&bill_call(args), &mut clock, None)
        .await
}
async fn soft_charge(service: &HfService, args: &Args<'_>) -> Decimal {
    unlogged(service, args).await.unwrap()
}
async fn logged_charge(service: &HfService, args: &Args<'_>) -> (Decimal, Option<Decimal>) {
    let call = bill_call(args);
    let mut stored = Stored::default();
    let mut ticker = clock;
    let charge = service.completion_cost(&call, &mut ticker, Some(&mut stored));
    (charge.await.unwrap(), stored.0)
}
async fn assert_response_cost(service: &HfService, args: &Args<'_>, hit: bool, expected: Decimal) {
    let call = bill_call(args);
    let cost = response_cost::<_, Stored, _, _>(service, &call, Some(hit), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(cost, expected);
}
#[test]
fn full_prices_preserve_all_catalog_views() {
    let (service, _log) = hf_service(1);
    let prices = FullPrices(&service.lookup, None);
    let model = "gpt-4o";
    let provider = Some("openai");
    let has_rate = |record: &PriceRecord| {
        let rate = record.get("input_cost_per_token");
        matches!(rate, Some(Scalar::Number(price)) if price.to_string() == "0.001")
    };
    assert!(has_rate(&prices.raw_cost_map_entry(model).unwrap()));
    let info = prices.effective_model_info(model, provider).unwrap();
    assert!(has_rate(&info));
    let resolved = prices.effective_priced_model(model, provider).unwrap();
    assert!(has_rate(&resolved.record));
    assert_eq!(service.lookup.cache.cache_info().misses, 0);
}
fn assert_soft(service: &HfService) {
    let lookup = &service.lookup;
    let record = lookup.effective_model_info(EXPLICIT_KEY, HF).unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
}
fn assert_max_tokens(service: &HfService, key: &str) {
    let record = service.lookup.effective_model_info(key, HF).unwrap();
    let max = record.get("max_tokens");
    assert!(matches!(max, Some(Scalar::Number(value)) if value.as_i64() == Some(4096)));
}
fn assert_no_helper_entry(service: &HfService, key: &str) {
    assert!(service.lookup.cache.find(key, HF, None).is_none());
}
async fn prefetch_expect(service: &HfService, log: &FetchLog, args: &Args<'_>, key: Option<&str>) {
    let _tools = prefetch_for_charge(
        service,
        &bill_call(args),
        false,
        DateTime::UNIX_EPOCH,
        Arc::new(ToolReads::default()),
    )
    .await;
    let urls: Vec<String> = key.map(config_url).into_iter().collect();
    assert_eq!(log.urls(), urls);
    if let Some(expected) = key {
        assert_max_tokens(service, expected);
    }
}
#[tokio::test]
async fn a_chat_call_is_priced_through_the_effective_lookup() {
    let (service, _log) = hf_service(0);
    let usage = chat_usage();
    let response = hf_response(&usage, None, "gpt-4o");
    let args = billing_args(Some(&response), "gpt-4o", Some("openai"), None);
    let expected = (dec("0.02"), Some(dec("0.02")));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(sync_charge(&service, &args), dec("0.02"));
}
#[tokio::test]
async fn the_configured_discount_reaches_the_charge() {
    let mut adjustments = AdjustmentSettings::default();
    adjustments
        .cost_discount_config
        .insert("openai".to_owned(), AdjustmentEntry::Percent(dec("0.5")));
    let client = TestClient(Arc::new(FetchLog::default()), None);
    let service = configured_service(&adjustments, client, 0, TogetherLimits::default());
    let usage = chat_usage();
    let response = hf_response(&usage, None, "gpt-4o");
    let args = billing_args(Some(&response), "gpt-4o", Some("openai"), None);
    assert_eq!(soft_charge(&service, &args).await, dec("0.01"));
}
#[tokio::test]
async fn a_cache_hit_costs_nothing() {
    let (service, _log) = hf_service(0);
    let usage = chat_usage();
    let response = hf_response(&usage, None, "gpt-4o");
    let args = billing_args(Some(&response), "gpt-4o", Some("openai"), None);
    assert_response_cost(&service, &args, false, dec("0.02")).await;
    assert_response_cost(&service, &args, true, dec("0")).await;
}
#[tokio::test]
async fn the_provider_header_wins_over_the_token_prices() {
    let (service, _log) = hf_service(0);
    let usage = chat_usage();
    let hidden = header();
    let response = hf_response(&usage, Some(&hidden), "gpt-4o");
    let args = billing_args(Some(&response), "gpt-4o", Some("openai"), None);
    assert_response_cost(&service, &args, false, dec("0.5")).await;
}
#[tokio::test]
async fn an_image_call_is_priced_by_the_provider_image_policy() {
    let (service, _log) = hf_service(0);
    let kind = Some(CallType::ImageGeneration);
    let mut args = billing_args(None, "dall-e-3", Some("openai"), kind);
    args.charge.response.image.response = ImageResponseView::Image(&IMAGE);
    assert_eq!(soft_charge(&service, &args).await, dec("0.04"));
}
#[test]
fn the_slot_builds_the_shared_service_from_the_bundled_catalog() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("TOGETHER_AI_4_B".to_owned(), "6".to_owned())]),
    }
    .load("litellm_settings:\n  DEFAULT_MAX_LRU_CACHE_SIZE: 7\n")
    .expect("the configured cache size loads");
    let state = shared(
        Arc::new(CatalogStore::bundled()),
        transport(),
        BTreeMap::new(),
    )
    .unwrap();
    let slot = Slot::new(&config, &state);
    let service = slot.service.unwrap();
    assert_eq!(service.tiers.chat, [6, 8, 21, 41, 80, 110]);
    let hf = service.hf.as_ref().unwrap();
    assert_eq!(hf.base_url.as_str(), HF_CONFIG_BASE_URL);
    assert!(Arc::ptr_eq(&hf.client.policy, &state.http.policy));
    assert!(Arc::ptr_eq(&hf.client.deployments, &state.http.deployments));
    assert_eq!(service.lookup.cache.cache_info().maxsize, 7);
}
fn transport() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}
#[tokio::test]
async fn charge_prefetches_hf_metadata() {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let args = billing_args(Some(&response), "org/model", HF, None);
    assert_eq!(soft_charge(&service, &args).await, Decimal::ZERO);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_max_tokens(&service, EXPLICIT_KEY);
}
#[tokio::test]
async fn charge_caches_the_config() {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let args = billing_args(Some(&response), "org/model", HF, None);
    assert_response_cost(&service, &args, false, Decimal::ZERO).await;
    assert_eq!(log.calls(), 1);
    soft_charge(&service, &args).await;
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn absent_billing_model_skips_the_fetch() {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.billing.model = None;
    prefetch_expect(&service, &log, &args, None).await;
}
#[tokio::test]
async fn inferred_provider_prefetches_under_the_price_key() {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.billing.model = Some(EXPLICIT_KEY);
    args.billing.custom_llm_provider = None;
    assert_eq!(soft_charge(&service, &args).await, Decimal::ZERO);
    assert_eq!(log.urls().as_slice(), [INFERRED_URL]);
    assert_max_tokens(&service, INFERRED_KEY);
}
#[tokio::test]
async fn skipped_charges_skip_hf_prefetch() {
    let (service, log) = hf_service(64);
    let cached = billing_args(None, "org/model", HF, None);
    assert_response_cost(&service, &cached, true, Decimal::ZERO).await;
    let usage = chat_usage();
    let hidden = header();
    let response = hf_response(&usage, Some(&hidden), "org/model");
    let args = billing_args(Some(&response), "org/model", HF, None);
    assert_response_cost(&service, &args, false, dec("0.5")).await;
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn pending_transport_keeps_the_soft_charge() {
    let tiers = TogetherLimits::default();
    let client = TestClient(Arc::new(FetchLog::default()), Some(Arc::new(Notify::new())));
    let service = configured_service(&AdjustmentSettings::default(), client, 64, tiers);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let args = billing_args(Some(&response), "org/model", HF, None);
    assert_eq!(sync_charge(&service, &args), Decimal::ZERO);
}
#[tokio::test]
async fn poll_runs_the_prefetch_before_pricing() {
    let log = Arc::new(FetchLog::default());
    let release = Arc::new(Notify::new());
    let client = TestClient(Arc::clone(&log), Some(Arc::clone(&release)));
    let tiers = TogetherLimits::default();
    let service = configured_service(&AdjustmentSettings::default(), client, 64, tiers);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let args = billing_args(Some(&response), "org/model", HF, None);
    let call = bill_call(&args);
    let mut ticker = clock;
    let future = service.completion_cost::<Stored, _>(&call, &mut ticker, None);
    let mut charge = future.into_future();
    assert!(charge.as_mut().now_or_never().is_none());
    assert_eq!(log.calls(), 1);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    let hits = service.lookup.cache.cache_info().hits;
    release.notify_one();
    let settled = charge.await.expect("the model is priced");
    assert_eq!(settled, Decimal::ZERO);
    assert_eq!(log.calls(), 1);
    assert!(service.lookup.cache.cache_info().hits > hits);
    assert_max_tokens(&service, EXPLICIT_KEY);
}
#[rstest]
#[case::response_model(None, "huggingface", "other/model", Some("huggingface/other/model"))]
#[case::hidden_provider(Some(HIDDEN_HF), "openai", INFERRED_KEY, Some("openai/org/model"))]
#[case::invalid_hidden(Some(INVALID_PROVIDER), "huggingface", INFERRED_KEY, None)]
#[case::empty_hidden(Some("{}"), "huggingface", INFERRED_KEY, Some(EXPLICIT_KEY))]
#[tokio::test]
async fn prefetch_key_follows_response_hidden_and_provider(
    #[case] hidden: Option<&str>,
    #[case] provider: &str,
    #[case] response_model: &str,
    #[case] expected_key: Option<&str>,
) {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let fields = hidden.map(hidden_fields);
    let response = hf_response(&usage, fields.as_ref(), response_model);
    let args = billing_args(Some(&response), INFERRED_KEY, Some(provider), None);
    prefetch_expect(&service, &log, &args, expected_key).await;
}
#[tokio::test]
async fn explicit_pricing_drops_the_region_prefix() {
    let (service, log) = hf_service(64);
    let mut args = billing_args(None, INFERRED_KEY, HF, None);
    args.billing.region_name = Some("eu");
    args.billing.custom_pricing = Some(true);
    prefetch_expect(&service, &log, &args, Some(EXPLICIT_KEY)).await;
}
#[rstest]
#[case::ordinary(None, None, None, vec![EXPLICIT_KEY])]
#[case::custom_seconds(Some(dec("2")), None, None, vec![EXPLICIT_KEY])]
#[case::session(None, Some(SERVED), None, vec![SERVED, EXPLICIT_KEY, "org/asr"])]
#[case::priced_session(None, Some(REGIONAL_KEY), None, vec![REGIONAL_KEY, "org/asr"])]
#[case::base(None, Some(SERVED), Some(REGIONAL_KEY), vec![REGIONAL_KEY, "org/asr"])]
#[tokio::test]
async fn realtime_provider_is_filtered_for_prefetch(
    #[case] rate: Option<Decimal>,
    #[case] session: Option<&str>,
    #[case] base: Option<&str>,
    #[case] keys: Vec<&str>,
) {
    let (service, log) = hf_service(64);
    let mut results = Vec::new();
    if let Some(model) = session {
        let event = r#"{"type":"session.created","session":{"model":"MODEL","input_audio_transcription":{"model":"org/asr"}}}"#;
        results.push(hidden_fields(&event.replace("MODEL", model)));
        let completed = r#"{"type":"conversation.item.input_audio_transcription.completed"}"#;
        results.push(hidden_fields(completed));
    }
    let record = &realtime_record(results);
    let usage = &chat_usage();
    let response = ResponseView::Realtime { record, usage };
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.billing.call_type = Some(CallType::PrivateArealtime);
    args.billing.base_model = base;
    args.charge.custom_cost_per_second = rate;
    assert_eq!(soft_charge(&service, &args).await, Decimal::ZERO);
    let mut urls: Vec<_> = keys.into_iter().map(config_url).collect();
    assert_eq!(log.urls(), urls);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    let chat = hf_response(usage, None, INFERRED_KEY);
    soft_charge(&service, &billing_args(Some(&chat), "org/model", HF, None)).await;
    urls.push(EXPLICIT_URL.to_owned());
    assert_eq!(log.urls(), urls);
    assert_max_tokens(&service, EXPLICIT_KEY);
}
#[rstest]
#[case::speech(None, ResponseKind::Speech, Some(INFERRED_KEY))]
#[case::async_speech(Some(CallType::Aspeech), ResponseKind::Chat, Some(INFERRED_KEY))]
#[case::transcription(None, ResponseKind::Transcription, Some(INFERRED_KEY))]
#[case::async_transcription(Some(CallType::Atranscription), ResponseKind::Chat, Some(INFERRED_KEY))]
#[case::inferred_send_message(None, ResponseKind::SendMessage, None)]
#[case::send_message(Some(CallType::SendMessage), ResponseKind::Chat, None)]
#[case::asend_message(Some(CallType::AsendMessage), ResponseKind::Chat, None)]
#[case::call_mcp_tool(Some(CallType::CallMcpTool), ResponseKind::Chat, None)]
#[case::vector_store(Some(CallType::VectorStoreSearch), ResponseKind::Chat, None)]
#[case::async_vector_store(Some(CallType::AvectorStoreSearch), ResponseKind::Chat, None)]
#[tokio::test]
async fn special_call_metadata_key(
    #[case] call_type: Option<CallType>,
    #[case] kind: ResponseKind,
    #[case] key: Option<&str>,
) {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_typed(kind, BillingUsage::Chat(&usage));
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.billing.call_type = call_type;
    prefetch_expect(&service, &log, &args, key).await;
    assert_no_helper_entry(&service, INFERRED_KEY);
}
#[rstest]
#[case::ordinary(None, None, "0", 2)]
#[case::custom_tokens(Some(custom_tokens()), None, "0.2", 0)]
#[case::custom_seconds(None, Some(dec("2")), "4", 1)]
#[tokio::test]
async fn logged_charge_fetches_by_rate(
    #[case] tokens: Option<CustomCostPerToken>,
    #[case] seconds: Option<Decimal>,
    #[case] cost: &str,
    #[case] count: usize,
) {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.charge.custom_cost_per_token = tokens;
    args.charge.custom_cost_per_second = seconds;
    args.charge.total_time = seconds.map(|_| dec("2000"));
    let expected = (dec(cost), Some(dec(cost)));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls(), vec![EXPLICIT_URL.to_owned(); count]);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), count);
    if seconds.is_some() {
        assert_no_helper_entry(&service, EXPLICIT_KEY);
        assert_max_tokens(&service, EXPLICIT_KEY);
    }
}
#[tokio::test]
async fn unmapped_replicate_skips_the_prefetch() {
    let (service, log) = hf_service(64);
    let args = billing_args(None, "huggingface/org/replicate-demo", None, None);
    prefetch_expect(&service, &log, &args, None).await;
}
#[rstest]
#[case::search(CallType::Search)]
#[case::async_search(CallType::Asearch)]
#[tokio::test]
async fn search_prefetches_the_provider_category(#[case] call_type: CallType) {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, "foo");
    let args = billing_args(Some(&response), "huggingface/foo", None, Some(call_type));
    let failure = unlogged(&service, &args).await.unwrap_err();
    let expected = "betterlite has no executable adapter for the huggingface provider";
    assert_eq!(failure.to_string(), expected);
    assert_eq!(log.urls().as_slice(), [SEARCH_URL]);
    assert_no_helper_entry(&service, SEARCH_KEY);
    assert_max_tokens(&service, SEARCH_KEY);
}
#[tokio::test]
async fn video_without_duration_or_with_reported_cost_skips_hf_prefetch() {
    let (service, log) = hf_service(64);
    let mut args = billing_args(None, INFERRED_KEY, HF, Some(CallType::CreateVideo));
    prefetch_expect(&service, &log, &args, None).await;
    args.charge.response.video_usage = Some(video_usage(None, None));
    prefetch_expect(&service, &log, &args, None).await;
    args.charge.response.video_usage = Some(video_usage(Some(dec("5")), Some(dec("1.5"))));
    assert_eq!(soft_charge(&service, &args).await, dec("1.5"));
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn regional_response_prefetches_the_regional_key() {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let hidden = hidden_fields(r#"{"region_name": "eu"}"#);
    let response = hf_response(&usage, Some(&hidden), "huggingface/org/model");
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.billing.region_name = Some("us");
    prefetch_expect(&service, &log, &args, Some(REGIONAL_KEY)).await;
}
#[tokio::test]
async fn logged_hf_charge_without_usage_skips_the_full_record() {
    let (service, log) = hf_service(64);
    let response = hf_typed(ResponseKind::Chat, BillingUsage::Absent);
    let args = billing_args(Some(&response), "org/model", HF, None);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
}
#[rstest]
#[case::disabled(0, 2, 4)]
#[case::enabled(1, 1, 1)]
#[tokio::test]
async fn batch_logged_charge_obeys_cache_capacity(
    #[case] capacity: i64,
    #[case] first: usize,
    #[case] repeated: usize,
) {
    let (service, log) = hf_service(capacity);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    args.billing.call_type = Some(CallType::RetrieveBatch);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls(), vec![EXPLICIT_URL.to_owned(); first]);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), repeated);
}
#[tokio::test]
async fn batch_pricing_does_not_promote_helper_entries() {
    let (service, log) = hf_service(2);
    let first = billing_args(None, "a", HF, None);
    let second = billing_args(None, "b", HF, None);
    let batch = billing_args(None, "a", HF, Some(CallType::RetrieveBatch));
    let third = billing_args(None, "c", HF, None);
    assert_eq!(soft_charge(&service, &first).await, Decimal::ZERO);
    assert_eq!(soft_charge(&service, &second).await, Decimal::ZERO);
    assert_eq!(soft_charge(&service, &batch).await, Decimal::ZERO);
    assert_eq!(soft_charge(&service, &third).await, Decimal::ZERO);
    assert_eq!(soft_charge(&service, &second).await, Decimal::ZERO);
    let urls = ["a", "b", "a", "c"].map(|name| config_url(&format!("huggingface/{name}")));
    assert_eq!(log.urls(), urls);
}
#[rstest]
#[case::missing(None)]
#[case::valid(Some(OcrUsage::default()))]
#[tokio::test]
async fn ocr_requires_valid_usage_before_download(#[case] usage: Option<OcrUsage>) {
    let (service, log) = hf_service(64);
    let billing = OcrBilling {
        kind: OcrResponseKind::Ocr,
        usage,
    };
    let mut args = billing_args(None, INFERRED_KEY, HF, Some(CallType::Ocr));
    args.charge.ocr_billing = Some(&billing);
    let price = unlogged(&service, &args).await;
    assert_eq!(price.is_ok(), billing.usage.is_some());
    assert_eq!(log.calls(), usize::from(billing.usage.is_some()));
}
#[rstest]
#[case::token(true)]
#[case::second(false)]
#[tokio::test]
async fn search_custom_rates_fill_the_full_cache(#[case] token_rate: bool) {
    let (service, log) = hf_service(64);
    let mut args = billing_args(None, "huggingface/foo", None, Some(CallType::Search));
    if token_rate {
        args.charge.custom_cost_per_token = Some(custom_tokens());
    } else {
        args.charge.custom_cost_per_second = Some(dec("2"));
        args.charge.total_time = Some(dec("2000"));
    }
    prefetch_expect(&service, &log, &args, Some(SEARCH_KEY)).await;
    assert_no_helper_entry(&service, SEARCH_KEY);
    let second = billing_args(None, SEARCH_KEY, HF, None);
    soft_charge(&service, &second).await;
    assert_eq!(log.urls().as_slice(), [SEARCH_URL, SEARCH_URL]);
}
#[tokio::test]
async fn video_deployment_pricing_skips_hf_prefetch() {
    let fixture = r#"{"metadata": {"model_info": {"output_cost_per_second": 0.5}}}"#;
    let params = hidden_fields(fixture);
    let (service, log) = hf_service(64);
    let mut args = billing_args(None, INFERRED_KEY, HF, Some(CallType::CreateVideo));
    args.billing.custom_pricing = Some(true);
    args.charge.logging.params = Some(&params);
    args.charge.response.video_usage = Some(video_usage(Some(dec("5")), None));
    assert_eq!(soft_charge(&service, &args).await, dec("2.5"));
    args.charge.response.video_usage = Some(video_usage(Some(dec("5")), Some(dec("1.5"))));
    assert_eq!(soft_charge(&service, &args).await, dec("2.5"));
    assert_eq!(log.calls(), 0);
}
#[rstest]
#[case::replicate("huggingface/org/replicate-demo", "org/replicate-demo")]
#[case::together(TOGETHER, "togethercomputer/example-7b")]
#[tokio::test]
async fn video_fetches_the_resolved_repository(#[case] billing: &str, #[case] expected_key: &str) {
    let (service, log) = hf_service(64);
    let mut args = billing_args(None, billing, None, Some(CallType::CreateVideo));
    args.charge.response.video_usage = Some(video_usage(Some(dec("5")), None));
    prefetch_expect(&service, &log, &args, Some(expected_key)).await;
    assert_no_helper_entry(&service, expected_key);
}
#[rstest]
#[case::higher("TOGETHER_AI_4_B", "7", "together-ai-up-to-4b")]
#[case::negative("TOGETHER_AI_8_B", "-1", "together-ai-8.1b-21b")]
#[tokio::test]
async fn together_threshold_environment_changes_the_target(
    #[case] name: &str,
    #[case] value: &str,
    #[case] key: &str,
) {
    let log = Arc::new(FetchLog::default());
    let client = TestClient(Arc::clone(&log), None);
    let lookup = BTreeMap::from([(name.to_owned(), value.to_owned())]);
    let config = ConfigLoader { lookup }.load("").unwrap();
    let tiers = config.sections.full_model_metadata.together;
    let service = configured_service(&AdjustmentSettings::default(), client, 64, tiers);
    let args = billing_args(None, TOGETHER, None, None);
    prefetch_expect(&service, &log, &args, Some(key)).await;
}
#[rstest]
#[case::ordinary(false)]
#[case::custom_second(true)]
#[tokio::test]
async fn transcription_duration_breakdown_follows_normalized_usage(#[case] custom_second: bool) {
    let (service, log) = hf_service(64);
    let duration = TranscriptionUsage::Duration { seconds: 12.5_f64 };
    let usage = BillingUsage::Transcription(&duration);
    let response = hf_typed(ResponseKind::Transcription, usage);
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    if custom_second {
        args.charge.custom_cost_per_second = Some(dec("2"));
        args.charge.total_time = Some(dec("2000"));
        let custom = (dec("4"), Some(dec("4")));
        assert_eq!(logged_charge(&service, &args).await, custom);
        assert_eq!(log.calls(), 0);
        return;
    }
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls().as_slice(), [INFERRED_URL]);
    assert_no_helper_entry(&service, INFERRED_KEY);
    assert_max_tokens(&service, INFERRED_KEY);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 1);
}
#[rstest]
#[case::tools(None, false, 2)]
#[case::tools_custom(None, true, 1)]
#[case::usage(Some(r#"{"server_tool_use":{"web_search_requests":1}}"#), false, 2)]
#[case::usage_custom(Some(r#"{"server_tool_use":{"web_search_requests":1}}"#), true, 1)]
#[case::zero(Some(r#"{"server_tool_use":{"web_search_requests":0}}"#), true, 1)]
#[case::maps(Some(MAPS), true, 1)]
#[tokio::test]
async fn web_search_tools_fetch_model_info_independently(
    #[case] details: Option<&str>,
    #[case] custom: bool,
    #[case] fetches: usize,
) {
    let (service, log) = hf_service(64);
    let mut fields = hidden_fields(CHAT_USAGE);
    fields.extend(details.map(hidden_fields).unwrap_or_default());
    let usage = usage_from_mapping(&fields).unwrap();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    if details.is_none() {
        args.charge.tools.response = serde_json::from_str(WEB_SEARCH).unwrap();
    }
    args.charge.custom_cost_per_token = custom.then(custom_tokens);
    let expected = if custom { dec("0.2") } else { Decimal::ZERO };
    assert_eq!(soft_charge(&service, &args).await, expected);
    assert_eq!(log.urls(), vec![EXPLICIT_URL.to_owned(); fetches]);
    if custom {
        assert_no_helper_entry(&service, EXPLICIT_KEY);
    }
    assert_max_tokens(&service, EXPLICIT_KEY);
}
#[rstest]
#[case::empty_output(true)]
#[case::no_projection(false)]
#[tokio::test]
async fn responses_without_search_output_skip_metadata(#[case] projected: bool) {
    let (service, log) = hf_service(1);
    let raw = r#"{"input_tokens":10,"output_tokens":5,"total_tokens":15,"input_tokens_details":{"web_search_requests":1}}"#;
    let usage = serde_json::from_str(raw).unwrap();
    let response = hf_typed(ResponseKind::Responses, BillingUsage::Response(&usage));
    let mut args = billing_args(Some(&response), "org/model", HF, None);
    if projected {
        args.charge.tools.response =
            serde_json::from_str(r#"{"responses":{"output":[]}}"#).unwrap();
    }
    args.charge.custom_cost_per_token = Some(custom_tokens());
    soft_charge(&service, &args).await;
    assert_eq!(log.calls(), 0);
    assert_soft(&service);
}
#[rstest]
#[case::web(EXPLICIT_KEY, None, 1)]
#[case::maps(EXPLICIT_KEY, Some(1), 1)]
#[case::unsafe_path("huggingface/../model", None, 0)]
#[tokio::test]
async fn tool_pricing_retries_by_prefix(
    #[case] model: &str,
    #[case] maps: Option<i64>,
    #[case] fetches: usize,
) {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, model);
    let mut args = billing_args(Some(&response), model, Some("openai"), None);
    args.charge.tools.google_maps_requests = maps;
    if maps.is_none() {
        args.charge.tools.response = serde_json::from_str(WEB_SEARCH).unwrap();
    }
    let failure = unlogged(&service, &args).await.unwrap_err();
    assert!(matches!(failure, CompletionCostError::Price(_)));
    assert_eq!(log.calls(), 0);
    args.charge.custom_cost_per_token = Some(custom_tokens());
    assert_eq!(soft_charge(&service, &args).await, dec("0.2"));
    assert_eq!(log.urls(), vec![EXPLICIT_URL.to_owned(); fetches]);
    assert_eq!(soft_charge(&service, &args).await, dec("0.2"));
    assert_eq!(log.calls(), fetches);
}
#[tokio::test]
async fn hf_image_response_prices_from_deployment_without_fetching() {
    let fixture = r#"{"metadata": {"model_info": {"input_cost_per_image": 0.25}}}"#;
    let params = hidden_fields(fixture);
    let (service, log) = hf_service(64);
    let mut args = billing_args(None, INFERRED_KEY, HF, Some(CallType::ImageGeneration));
    args.billing.custom_pricing = Some(true);
    args.charge.logging.params = Some(&params);
    args.charge.response.image.response = ImageResponseView::Image(&IMAGE);
    assert_eq!(soft_charge(&service, &args).await, dec("0.25"));
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn full_record_eviction_rebuilds_each_charge() {
    let (service, log) = hf_service(1);
    let usage = chat_usage();
    let response = hf_response(&usage, None, INFERRED_KEY);
    let hf_call = billing_args(Some(&response), "org/model", HF, None);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &hf_call).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL, EXPLICIT_URL]);
    let openai_response = hf_response(&usage, None, "gpt-4o");
    let openai_args = billing_args(Some(&openai_response), "gpt-4o", Some("openai"), None);
    assert_eq!(soft_charge(&service, &openai_args).await, dec("0.02"));
    assert_eq!(log.calls(), 2);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    let mut custom = billing_args(Some(&response), "org/model", HF, None);
    custom.charge.custom_cost_per_second = Some(dec("2"));
    custom.charge.total_time = Some(dec("2000"));
    let custom_expected = (dec("4"), Some(dec("4")));
    assert_eq!(logged_charge(&service, &custom).await, custom_expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL; 3]);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(logged_charge(&service, &custom).await, custom_expected);
    assert_eq!(log.calls(), 3);
}
#[tokio::test]
async fn eviction_leaves_a_soft_record_until_the_next_charge() {
    let (service, log) = hf_service(1);
    let args = billing_args(None, INFERRED_KEY, HF, None);
    soft_charge(&service, &args).await;
    assert_max_tokens(&service, EXPLICIT_KEY);
    let lookup = &service.lookup;
    let provider = Some("openai");
    lookup.prefetch_model_info("gpt-4o", provider, None).await;
    assert_soft(&service);
    soft_charge(&service, &args).await;
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL; 2]);
    let (disabled, disabled_log) = hf_service(0);
    assert_eq!(soft_charge(&disabled, &args).await, Decimal::ZERO);
    assert_soft(&disabled);
    assert_eq!(disabled_log.calls(), 1);
}
#[tokio::test]
async fn winning_candidate_owns_the_deferred_tool_metadata_fetch() {
    let (service, log) = hf_service(64);
    let usage = chat_usage();
    let response = hf_response(&usage, None, EXPLICIT_KEY);
    let mut args = billing_args(Some(&response), "gpt-4o", Some("openai"), None);
    args.charge.tools.response = serde_json::from_str(WEB_SEARCH).unwrap();
    let expected = (dec("0.02"), Some(dec("0.02")));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 0);
}
#[rstest]
#[case::custom_pricing((Some(true), None, EXPLICIT_KEY, INFERRED_KEY))]
#[case::base_model((None, Some("org/base"), "huggingface/org/base", "org/base"))]
#[tokio::test]
async fn realtime_prefetch_keeps_the_selected_model_for_pricing_overrides(
    #[case] case: (Option<bool>, Option<&str>, &str, &str),
) {
    let (custom_pricing, base_model, selected, resolved) = case;
    let record = &realtime_record(Vec::new());
    let usage = &chat_usage();
    let response = ResponseView::Realtime { record, usage };
    let (service, log) = hf_service(64);
    let mut args = billing_args(Some(&response), EXPLICIT_KEY, None, None);
    args.billing.call_type = Some(CallType::PrivateArealtime);
    args.billing.custom_pricing = custom_pricing;
    args.billing.base_model = base_model;
    assert_eq!(soft_charge(&service, &args).await, Decimal::ZERO);
    assert_eq!(log.urls(), vec![config_url(selected), config_url(resolved)]);
}
