#![cfg(test)]

use std::future::IntoFuture as _;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::cost_adjustments::{AdjustmentEntry, Settings as AdjustmentSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::cost::call_price::CustomCostPerToken;
use betterlite_core::cost::completion::args::{
    ChargeInputs, CompletionArgs, ResponseParts, ToolInputs,
};
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings, NoHfConfig};
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::prepare::{
    BillingTokenCounter, CompletionBillingInput, ResponseView, TypedResponse,
};
use betterlite_core::cost::realtime::RealtimeBilling;
use betterlite_core::cost::special::replicate::ReplicateStamps;
use betterlite_core::cost::special::request::{
    ImageParts, LoggingView, TranscriptionDuration, VideoUsage,
};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
use betterlite_logging::fields::usage::Usage;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog, UnknownFields};
use betterlite_models::cost_usage::transcription::TranscriptionUsage;
use betterlite_models::decisions::Json;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::image_cost::ImageBilling;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::tool_fees::billing::BuiltInToolParams;
use betterlite_models::tool_signals::response::{OtherView, ToolBillingResponse};
use betterlite_models::usage_sum::Usage as SumUsage;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_tokenizer::count::error::CountError;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::str::FromStr as _;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

use crate::server::shared_state::shared;
use crate::state::cost_service::Slot;

use super::response::{prefetch_for_charge, response_cost};
use super::{Call, CostService, Policies};

const CATALOG: &str = r#"{"gpt-4o": {"litellm_provider": "openai", "mode": "chat", "input_cost_per_token": 0.001, "output_cost_per_token": 0.002}, "dall-e-3": {"litellm_provider": "openai", "mode": "image_generation", "input_cost_per_token": 0, "output_cost_per_token": 0, "input_cost_per_image": 0.04}, "huggingface/eu/org/model": {"litellm_provider": "huggingface", "mode": "chat", "input_cost_per_token": 0, "output_cost_per_token": 0}}"#;
const EXPLICIT_URL: &str = "https://huggingface.co/huggingface/org/model/raw/main/config.json";
const INFERRED_URL: &str = "https://huggingface.co/org/model/raw/main/config.json";
const SEARCH_URL: &str = "https://huggingface.co/huggingface/search/raw/main/config.json";
const EXPLICIT_KEY: &str = "huggingface/org/model";
const INFERRED_KEY: &str = "org/model";
const SEARCH_KEY: &str = "huggingface/search";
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
fn parsed_catalog() -> Arc<ModelCatalog> {
    let catalog = ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Warn)
        .expect("the fixture catalog parses");
    Arc::new(catalog)
}
fn service(adjustments: &AdjustmentSettings) -> CostService<ProviderFormulas, NoHfConfig> {
    configured_service(adjustments, NoHfConfig, 0, BTreeMap::new())
}
fn configured_service<Client: ModelInfoClient + 'static>(
    adjustments: &AdjustmentSettings,
    client: Client,
    capacity: i64,
    environment: BTreeMap<String, String>,
) -> CostService<ProviderFormulas, Client> {
    let settings = LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    let lookup = CatalogLookup::new(CATALOG.as_bytes(), parsed_catalog(), settings)
        .expect("the fixture catalog parses");
    CostService::new(
        lookup,
        adjustments,
        Policies::native(),
        TimeZoneDatabase::from_env(),
    )
    .expect("the fixture catalog parses")
    .with_model_info(
        HfConfigClient {
            client,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        },
        ModelInfoCache::new(capacity),
    )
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
fn usage(prompt: i64, completion: i64) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt.saturating_add(completion),
        prompt_tokens_details: None,
        completion_tokens_details: None,
        server_tool_use: None,
        cost: None,
        extras: IndexMap::new(),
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
) -> CompletionArgs<'view> {
    CompletionArgs {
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
fn args<'view>(response: &'view ResponseView<'view>) -> CompletionArgs<'view> {
    billing_args(Some(response), "gpt-4o", Some("openai"), None)
}
fn bare_args<'view>(
    name: &'view str,
    prov: Option<&'view str>,
    kind: Option<CallType>,
) -> CompletionArgs<'view> {
    billing_args(None, name, prov, kind)
}
fn call_args<'view>(
    model: &'view str,
    prov: Option<&'view str>,
    kind: CallType,
) -> CompletionArgs<'view> {
    bare_args(model, prov, Some(kind))
}
fn hidden_fields(text: &str) -> IndexMap<String, Json> {
    let found: Json = serde_json::from_str(text).expect("the fixture is JSON");
    let Json::Object(fields) = found else {
        panic!("the fixture is an object");
    };
    fields
}
fn header() -> IndexMap<String, Json> {
    let fixture = r#"{"additional_headers": {"llm_provider-x-litellm-response-cost": 0.5}}"#;
    hidden_fields(fixture)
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
fn web_search_tools() -> ToolBillingResponse {
    let fixture = r#"{"other":{"usage":{"server_tool_use":{"web_search_requests":1}}}}"#;
    serde_json::from_str(fixture).expect("the tool fixture parses")
}
fn image_billing() -> ImageBilling {
    ImageBilling {
        image_count: 1,
        size: None,
        quality: None,
        usage: None,
    }
}
#[derive(Default)]
struct FetchLog {
    urls: Mutex<Vec<String>>,
}
impl FetchLog {
    fn calls(&self) -> usize {
        self.urls.lock().unwrap().len()
    }
    fn urls(&self) -> Vec<String> {
        self.urls.lock().unwrap().clone()
    }
    fn record(&self, url: &str) {
        self.urls.lock().unwrap().push(url.to_owned());
    }
}
fn hf_answer() -> FetchResponse {
    FetchResponse::new(
        200,
        Vec::new(),
        br#"{"max_position_embeddings":4096}"#.to_vec(),
    )
}
struct TestClient(Arc<FetchLog>, Option<Arc<Notify>>);
impl ModelInfoClient for TestClient {
    type Error = Infallible;

    async fn get(&self, request: &ModelInfoRequest) -> Result<FetchResponse, Self::Error> {
        self.0.record(&request.url);
        if let Some(release) = &self.1 {
            release.notified().await;
        }
        Ok(hf_answer())
    }
}
fn hf_service(capacity: i64) -> (CostService<ProviderFormulas, TestClient>, Arc<FetchLog>) {
    let log = Arc::new(FetchLog::default());
    let client = TestClient(Arc::clone(&log), None);
    let defaults = AdjustmentSettings::default();
    let service = configured_service(&defaults, client, capacity, BTreeMap::new());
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
        model: Some("org/model"),
        usage,
        service_tier: None,
        hidden_params: None,
    })
}
fn hf_args<'view>(response: &'view ResponseView<'view>) -> CompletionArgs<'view> {
    billing_args(Some(response), "org/model", Some("huggingface"), None)
}
fn bill_call<'call, 'args>(args: &'call CompletionArgs<'args>) -> Call<'call, 'args> {
    Call {
        args,
        counter: &COUNTER,
    }
}
async fn soft_charge<Client: ModelInfoClient + 'static>(
    service: &CostService<ProviderFormulas, Client>,
    args: &CompletionArgs<'_>,
) -> Decimal {
    let call = bill_call(args);
    service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap()
}
async fn logged_charge(
    service: &CostService<ProviderFormulas, TestClient>,
    args: &CompletionArgs<'_>,
) -> (Decimal, Option<Decimal>) {
    let call = bill_call(args);
    let mut stored = Stored::default();
    let charge = service
        .completion_cost(&call, &mut clock, Some(&mut stored))
        .await
        .unwrap();
    (charge, stored.0)
}
async fn assert_response_cost<Client: ModelInfoClient + 'static>(
    service: &CostService<ProviderFormulas, Client>,
    args: &CompletionArgs<'_>,
    cache_hit: bool,
    expected: Decimal,
) {
    let call = bill_call(args);
    let cost = response_cost::<_, Stored, _, _>(service, &call, Some(cache_hit), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(cost, expected);
}
fn assert_max_tokens<Client: ModelInfoClient>(
    service: &CostService<ProviderFormulas, Client>,
    key: &str,
) {
    let record = service
        .lookup
        .effective_model_info(key, Some("huggingface"))
        .unwrap();
    assert!(
        matches!(record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
}
fn assert_no_helper_entry<Client: ModelInfoClient>(
    service: &CostService<ProviderFormulas, Client>,
    key: &str,
) {
    let record = service.lookup.cache.find(key, Some("huggingface"), None);
    assert!(record.is_none());
}
async fn prefetch_expect<Client: ModelInfoClient>(
    service: &CostService<ProviderFormulas, Client>,
    log: &FetchLog,
    args: &CompletionArgs<'_>,
    key: Option<&str>,
) {
    prefetch_for_charge(service, args, false).await;
    let urls: Vec<String> = key.map(config_url).into_iter().collect();
    assert_eq!(log.urls(), urls);
    if let Some(expected) = key {
        assert_max_tokens(service, expected);
    }
}
#[tokio::test]
async fn a_chat_call_is_priced_through_the_effective_lookup() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "gpt-4o");
    let args = args(&response);
    let call = bill_call(&args);
    let mut stored = Stored::default();
    let charge = service
        .completion_cost(&call, &mut clock, Some(&mut stored))
        .await
        .unwrap();
    assert_eq!(charge, dec("0.02"));
    assert_eq!(stored.0, Some(dec("0.02")));
}
#[tokio::test]
async fn the_configured_discount_reaches_the_charge() {
    let mut adjustments = AdjustmentSettings::default();
    adjustments
        .cost_discount_config
        .insert("openai".to_owned(), AdjustmentEntry::Percent(dec("0.5")));
    let service = service(&adjustments);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "gpt-4o");
    let args = args(&response);
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, dec("0.01"));
}
#[tokio::test]
async fn a_cache_hit_costs_nothing() {
    let service = service(&AdjustmentSettings::default());
    let args = bare_args("gpt-4o", Some("openai"), None);
    assert_response_cost(&service, &args, true, dec("0")).await;
}
#[tokio::test]
async fn the_provider_header_wins_over_the_token_prices() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let hidden = header();
    let response = hf_response(&usage, Some(&hidden), "gpt-4o");
    let args = args(&response);
    assert_response_cost(&service, &args, false, dec("0.5")).await;
}
#[tokio::test]
async fn an_image_call_is_priced_by_the_provider_image_policy() {
    let service = service(&AdjustmentSettings::default());
    let image = image_billing();
    let mut args = bare_args("dall-e-3", Some("openai"), Some(CallType::ImageGeneration));
    args.charge.response.image.response = ImageResponseView::Image(&image);
    assert_eq!(soft_charge(&service, &args).await, dec("0.04"));
}
#[test]
fn the_slot_builds_the_shared_service_from_the_bundled_catalog() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  DEFAULT_MAX_LRU_CACHE_SIZE: 7\n")
    .expect("the configured cache size loads");
    let state = shared(
        BundledCatalog::default().get(),
        transport(),
        BTreeMap::new(),
    )
    .expect("the shared state builds");
    let slot = Slot::new(&config, &state);
    let service = slot
        .service
        .expect("the bundled catalog builds the service");
    let hf = service
        .hf
        .as_ref()
        .expect("the slot installs the Hugging Face metadata client");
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
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let args = hf_args(&response);
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_max_tokens(&service, EXPLICIT_KEY);
}
#[tokio::test]
async fn charge_caches_the_config() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let args = hf_args(&response);
    assert_response_cost(&service, &args, false, Decimal::ZERO).await;
    assert_eq!(log.calls(), 1);
    soft_charge(&service, &args).await;
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn absent_billing_model_skips_the_fetch() {
    let (service, log) = hf_service(64);
    let mut args = bare_args("org/model", Some("huggingface"), None);
    args.billing.model = None;
    prefetch_expect(&service, &log, &args, None).await;
}
#[tokio::test]
async fn inferred_provider_prefetches_under_the_price_key() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let mut args = hf_args(&response);
    args.billing.model = Some(EXPLICIT_KEY);
    args.billing.custom_llm_provider = None;
    assert_eq!(soft_charge(&service, &args).await, Decimal::ZERO);
    assert_eq!(log.urls().as_slice(), [INFERRED_URL]);
    assert_max_tokens(&service, INFERRED_KEY);
}
#[tokio::test]
async fn skipped_charges_skip_hf_prefetch() {
    let (service, log) = hf_service(64);
    let cached = bare_args("org/model", Some("huggingface"), None);
    assert_response_cost(&service, &cached, true, Decimal::ZERO).await;
    let usage = usage(10, 5);
    let hidden = header();
    let response = hf_response(&usage, Some(&hidden), "org/model");
    let args = hf_args(&response);
    assert_response_cost(&service, &args, false, dec("0.5")).await;
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn pending_transport_keeps_the_soft_charge() {
    let environment = BTreeMap::new();
    let client = TestClient(Arc::new(FetchLog::default()), Some(Arc::new(Notify::new())));
    let service = configured_service(&AdjustmentSettings::default(), client, 64, environment);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let args = hf_args(&response);
    let call = bill_call(&args);
    let settled = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .now_or_never()
        .expect("the synchronous charge settles without waiting for the config");
    assert_eq!(settled.unwrap(), Decimal::ZERO);
}
#[test]
fn sync_charge_returns_the_known_price() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "gpt-4o");
    let args = args(&response);
    let call = bill_call(&args);
    let settled = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .now_or_never()
        .expect("the synchronous charge settles")
        .expect("the mapped model is priced");
    assert_eq!(settled, dec("0.02"));
}
#[tokio::test]
async fn poll_runs_the_prefetch_before_pricing() {
    let log = Arc::new(FetchLog::default());
    let release = Arc::new(Notify::new());
    let client = TestClient(Arc::clone(&log), Some(Arc::clone(&release)));
    let environment = BTreeMap::new();
    let service = configured_service(&AdjustmentSettings::default(), client, 64, environment);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let args = hf_args(&response);
    let call = bill_call(&args);
    let mut ticker = clock;
    let mut charge = service
        .completion_cost::<Stored, _>(&call, &mut ticker, None)
        .into_future();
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
#[case::hidden_provider(
    Some(r#"{"custom_llm_provider": "huggingface"}"#),
    "openai",
    INFERRED_KEY,
    Some("openai/org/model")
)]
#[case::invalid_hidden(
    Some(r#"{"custom_llm_provider": 5}"#),
    "huggingface",
    INFERRED_KEY,
    None
)]
#[case::empty_hidden(Some("{}"), "huggingface", INFERRED_KEY, Some(EXPLICIT_KEY))]
#[tokio::test]
async fn prefetch_key_follows_response_hidden_and_provider(
    #[case] hidden: Option<&str>,
    #[case] provider: &str,
    #[case] response_model: &str,
    #[case] expected_key: Option<&str>,
) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let fields = hidden.map(hidden_fields);
    let response = hf_response(&usage, fields.as_ref(), response_model);
    let args = billing_args(Some(&response), INFERRED_KEY, Some(provider), None);
    prefetch_expect(&service, &log, &args, expected_key).await;
}
#[tokio::test]
async fn explicit_pricing_drops_the_region_prefix() {
    let (service, log) = hf_service(64);
    let mut args = bare_args("org/model", Some("huggingface"), None);
    args.billing.region_name = Some("eu");
    args.billing.custom_pricing = Some(true);
    prefetch_expect(&service, &log, &args, Some(EXPLICIT_KEY)).await;
}
#[tokio::test]
async fn realtime_provider_is_filtered_for_prefetch() {
    let (service, log) = hf_service(64);
    let record = RealtimeBilling {
        results: Vec::new(),
        usage: SumUsage::default(),
        service_tier: None,
    };
    let usage = usage(10, 5);
    let response = ResponseView::Realtime {
        record: &record,
        usage: &usage,
    };
    let args = hf_args(&response);
    prefetch_expect(&service, &log, &args, Some(EXPLICIT_KEY)).await;
}
#[rstest]
#[case::speech(None, ResponseKind::Speech)]
#[case::async_speech(Some(CallType::Aspeech), ResponseKind::Chat)]
#[case::transcription(None, ResponseKind::Transcription)]
#[case::async_transcription(Some(CallType::Atranscription), ResponseKind::Chat)]
#[tokio::test]
async fn speech_and_transcription_prefetch_without_the_prefix(
    #[case] call_type: Option<CallType>,
    #[case] kind: ResponseKind,
) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_typed(kind, BillingUsage::Chat(&usage));
    let mut args = hf_args(&response);
    args.billing.call_type = call_type;
    prefetch_expect(&service, &log, &args, Some(INFERRED_KEY)).await;
    assert_no_helper_entry(&service, INFERRED_KEY);
}
#[rstest]
#[case::inferred_send_message(None, ResponseKind::SendMessage)]
#[case::send_message(Some(CallType::SendMessage), ResponseKind::Chat)]
#[case::asend_message(Some(CallType::AsendMessage), ResponseKind::Chat)]
#[case::call_mcp_tool(Some(CallType::CallMcpTool), ResponseKind::Chat)]
#[tokio::test]
async fn protocol_calls_skip_hf_prefetch(
    #[case] call_type: Option<CallType>,
    #[case] kind: ResponseKind,
) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_typed(kind, BillingUsage::Chat(&usage));
    let mut args = hf_args(&response);
    args.billing.call_type = call_type;
    prefetch_expect(&service, &log, &args, None).await;
}
#[tokio::test]
async fn logged_hf_charge_fetches_helper_and_full_records() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let args = hf_args(&response);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL, EXPLICIT_URL]);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 2);
}
#[tokio::test]
async fn logged_hf_charge_with_custom_tokens_fetches_nothing() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let mut args = hf_args(&response);
    args.charge.custom_cost_per_token = Some(custom_tokens());
    let expected = (dec("0.2"), Some(dec("0.2")));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn logged_hf_charge_with_custom_seconds_fetches_the_full_record() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let mut args = hf_args(&response);
    args.charge.custom_cost_per_second = Some(dec("2"));
    args.charge.total_time = Some(dec("2000"));
    let expected = (dec("4"), Some(dec("4")));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn unmapped_replicate_skips_the_prefetch() {
    let (service, log) = hf_service(64);
    let args = bare_args("huggingface/org/replicate-demo", None, None);
    prefetch_expect(&service, &log, &args, None).await;
}
#[rstest]
#[case::search(CallType::Search)]
#[case::async_search(CallType::Asearch)]
#[tokio::test]
async fn search_prefetches_the_provider_category(#[case] call_type: CallType) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "foo");
    let args = billing_args(Some(&response), "huggingface/foo", None, Some(call_type));
    let call = bill_call(&args);
    let mut stored = Stored::default();
    let _result = service
        .completion_cost(&call, &mut clock, Some(&mut stored))
        .await;
    assert_eq!(log.urls().as_slice(), [SEARCH_URL]);
    assert_no_helper_entry(&service, SEARCH_KEY);
    assert_max_tokens(&service, SEARCH_KEY);
}
#[rstest]
#[case::vector_store(CallType::VectorStoreSearch)]
#[case::async_vector_store(CallType::AvectorStoreSearch)]
#[tokio::test]
async fn vector_store_search_skips_hf_prefetch(#[case] call_type: CallType) {
    let (service, log) = hf_service(64);
    let args = bare_args("org/model", Some("huggingface"), Some(call_type));
    prefetch_expect(&service, &log, &args, None).await;
}
#[tokio::test]
async fn reported_video_cost_skips_hf_prefetch() {
    let (service, log) = hf_service(64);
    let mut args = call_args("org/model", Some("huggingface"), CallType::CreateVideo);
    args.charge.response.video_usage = Some(video_usage(Some(dec("5")), Some(dec("1.5"))));
    assert_eq!(soft_charge(&service, &args).await, dec("1.5"));
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn regional_response_prefetches_the_regional_key() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let hidden = hidden_fields(r#"{"region_name": "eu"}"#);
    let response = hf_response(&usage, Some(&hidden), "huggingface/org/model");
    let mut args = hf_args(&response);
    args.billing.region_name = Some("us");
    prefetch_expect(&service, &log, &args, Some(REGIONAL_KEY)).await;
}
#[tokio::test]
async fn logged_hf_charge_without_usage_skips_the_full_record() {
    let (service, log) = hf_service(64);
    let response = hf_typed(ResponseKind::Chat, BillingUsage::Absent);
    let args = hf_args(&response);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
}
#[tokio::test]
async fn batch_logged_charge_uses_one_full_model_fetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let mut args = hf_args(&response);
    args.billing.call_type = Some(CallType::RetrieveBatch);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 1);
}
#[rstest]
#[case::token(true)]
#[case::second(false)]
#[tokio::test]
async fn search_custom_rates_fill_the_full_cache(#[case] token_rate: bool) {
    let (service, log) = hf_service(64);
    let mut args = bare_args("huggingface/foo", None, Some(CallType::Search));
    if token_rate {
        args.charge.custom_cost_per_token = Some(custom_tokens());
    } else {
        args.charge.custom_cost_per_second = Some(dec("2"));
        args.charge.total_time = Some(dec("2000"));
    }
    prefetch_expect(&service, &log, &args, Some(SEARCH_KEY)).await;
    assert_no_helper_entry(&service, SEARCH_KEY);
    let second = bare_args(SEARCH_KEY, Some("huggingface"), None);
    prefetch_for_charge(&service, &second, false).await;
    assert_eq!(log.urls().as_slice(), [SEARCH_URL, SEARCH_URL]);
}
#[tokio::test]
async fn video_without_duration_skips_hf_prefetch() {
    let (service, log) = hf_service(64);
    let mut args = call_args("org/model", Some("huggingface"), CallType::CreateVideo);
    prefetch_for_charge(&service, &args, false).await;
    args.charge.response.video_usage = Some(video_usage(None, None));
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn video_deployment_pricing_skips_hf_prefetch() {
    let fixture = r#"{"metadata": {"model_info": {"output_cost_per_second": 0.5}}}"#;
    let params = hidden_fields(fixture);
    let (service, log) = hf_service(64);
    let mut args = call_args("org/model", Some("huggingface"), CallType::CreateVideo);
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
#[case::together(
    "huggingface/togethercomputer/example-7b",
    "togethercomputer/example-7b"
)]
#[tokio::test]
async fn video_fetches_the_resolved_repository(#[case] billing: &str, #[case] expected_key: &str) {
    let (service, log) = hf_service(64);
    let mut args = bare_args(billing, None, Some(CallType::CreateVideo));
    args.charge.response.video_usage = Some(video_usage(Some(dec("5")), None));
    prefetch_expect(&service, &log, &args, Some(expected_key)).await;
    assert_no_helper_entry(&service, expected_key);
}
#[tokio::test]
async fn together_threshold_environment_changes_the_target() {
    let log = Arc::new(FetchLog::default());
    let client = TestClient(Arc::clone(&log), None);
    let environment = BTreeMap::from([("TOGETHER_AI_4_B".to_owned(), "7".to_owned())]);
    let service = configured_service(&AdjustmentSettings::default(), client, 64, environment);
    let args = bare_args("huggingface/togethercomputer/example-7b", None, None);
    prefetch_expect(&service, &log, &args, Some("together-ai-up-to-4b")).await;
}
#[rstest]
#[case::ordinary(false)]
#[case::custom_second(true)]
#[tokio::test]
async fn transcription_duration_breakdown_follows_normalized_usage(#[case] custom_second: bool) {
    let (service, log) = hf_service(64);
    let duration = TranscriptionUsage::Duration { seconds: 12.5_f64 };
    let response = hf_typed(
        ResponseKind::Transcription,
        BillingUsage::Transcription(&duration),
    );
    let mut args = hf_args(&response);
    if custom_second {
        args.charge.custom_cost_per_second = Some(dec("2"));
        args.charge.total_time = Some(dec("2000"));
        let custom_expected = (dec("4"), Some(dec("4")));
        assert_eq!(logged_charge(&service, &args).await, custom_expected);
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
#[case::ordinary(false)]
#[case::custom_tokens(true)]
#[tokio::test]
async fn web_search_tools_fetch_model_info_independently(#[case] custom_tokens_on: bool) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let mut args = hf_args(&response);
    args.charge.tools.response = web_search_tools();
    if custom_tokens_on {
        args.charge.custom_cost_per_token = Some(custom_tokens());
    }
    let expected = if custom_tokens_on {
        dec("0.2")
    } else {
        Decimal::ZERO
    };
    assert_eq!(soft_charge(&service, &args).await, expected);
    let fetches = usize::from(!custom_tokens_on).saturating_add(1);
    assert_eq!(log.urls(), vec![EXPLICIT_URL.to_owned(); fetches]);
    if custom_tokens_on {
        assert_no_helper_entry(&service, EXPLICIT_KEY);
    }
    assert_max_tokens(&service, EXPLICIT_KEY);
}
#[tokio::test]
async fn hf_image_response_prices_from_deployment_without_fetching() {
    let fixture = r#"{"metadata": {"model_info": {"input_cost_per_image": 0.25}}}"#;
    let params = hidden_fields(fixture);
    let (service, log) = hf_service(64);
    let image = image_billing();
    let mut args = call_args("org/model", Some("huggingface"), CallType::ImageGeneration);
    args.billing.custom_pricing = Some(true);
    args.charge.logging.params = Some(&params);
    args.charge.response.image.response = ImageResponseView::Image(&image);
    assert_eq!(soft_charge(&service, &args).await, dec("0.25"));
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn full_record_eviction_rebuilds_each_charge() {
    let (service, log) = hf_service(1);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/model");
    let hf_call = hf_args(&response);
    let zero = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &hf_call).await, zero);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL, EXPLICIT_URL]);
    let openai_response = hf_response(&usage, None, "gpt-4o");
    let openai_args = args(&openai_response);
    assert_eq!(soft_charge(&service, &openai_args).await, dec("0.02"));
    assert_eq!(log.calls(), 2);
    assert_no_helper_entry(&service, EXPLICIT_KEY);
    let mut custom = hf_args(&response);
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
async fn disabled_cache_keeps_the_soft_record() {
    let (service, log) = hf_service(0);
    let args = bare_args(INFERRED_KEY, Some("huggingface"), None);
    assert_eq!(soft_charge(&service, &args).await, Decimal::ZERO);
    let record = service
        .lookup
        .effective_model_info(EXPLICIT_KEY, Some("huggingface"))
        .unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn eviction_leaves_a_soft_record_until_the_next_charge() {
    let (service, log) = hf_service(1);
    let args = bare_args(INFERRED_KEY, Some("huggingface"), None);
    soft_charge(&service, &args).await;
    assert_max_tokens(&service, EXPLICIT_KEY);
    service
        .lookup
        .prefetch_model_info("gpt-4o", Some("openai"), None)
        .await;
    let record = service
        .lookup
        .effective_model_info(EXPLICIT_KEY, Some("huggingface"))
        .unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
    soft_charge(&service, &args).await;
    assert_max_tokens(&service, EXPLICIT_KEY);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL; 2]);
}
