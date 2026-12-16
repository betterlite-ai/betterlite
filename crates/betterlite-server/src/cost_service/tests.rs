#![cfg(test)]

use std::future::{Future, IntoFuture as _, pending, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};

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
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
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
const TOGETHER_URL: &str = "https://huggingface.co/together-ai-4.1b-8b/raw/main/config.json";
const SEARCH_URL: &str = "https://huggingface.co/huggingface/search/raw/main/config.json";
const REGIONAL_URL: &str = "https://huggingface.co/huggingface/eu/org/model/raw/main/config.json";

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).expect("the fixture is a decimal")
}
fn clock() -> SystemTime {
    UNIX_EPOCH
}
fn service(adjustments: &AdjustmentSettings) -> CostService<ProviderFormulas, NoHfConfig> {
    configured_service(adjustments, NoHfConfig, 0)
}
fn configured_service<Client>(
    adjustments: &AdjustmentSettings,
    client: Client,
    capacity: i64,
) -> CostService<ProviderFormulas, Client>
where
    Client: ModelInfoClient + 'static,
{
    let settings = LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    CostService::new(
        CatalogLookup::new(
            CATALOG.as_bytes(),
            Arc::new(
                ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Warn)
                    .expect("the fixture catalog parses"),
            ),
            settings,
        )
        .expect("the fixture catalog parses"),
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
fn args<'args>(response: &'args ResponseView<'args>) -> CompletionArgs<'args> {
    CompletionArgs {
        billing: CompletionBillingInput {
            model: Some("gpt-4o"),
            prompt: "",
            messages: &[],
            completion: "",
            call_type: None,
            custom_llm_provider: Some("openai"),
            region_name: None,
            router_model_id: None,
            custom_pricing: None,
            base_model: None,
            optional_params: None,
            service_tier: None,
            response: Some(response),
        },
        charge: charge_inputs(),
    }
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
#[tokio::test]
async fn a_chat_call_is_priced_through_the_effective_lookup() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "gpt-4o");
    let args = args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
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
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "gpt-4o");
    let args = args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = response_cost::<_, Stored, _, _>(&service, &call, Some(true), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, dec("0"));
}
#[tokio::test]
async fn the_provider_header_wins_over_the_token_prices() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let hidden = header();
    let response = hf_response(&usage, Some(&hidden), "gpt-4o");
    let args = args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = response_cost::<_, Stored, _, _>(&service, &call, Some(false), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, dec("0.5"));
}
#[tokio::test]
async fn an_image_call_is_priced_by_the_provider_image_policy() {
    let service = service(&AdjustmentSettings::default());
    let image = ImageBilling {
        image_count: 1,
        size: None,
        quality: None,
        usage: None,
    };
    let response = ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Image,
        model: Some("dall-e-3"),
        usage: BillingUsage::Absent,
        service_tier: None,
        hidden_params: None,
    });
    let mut args = args(&response);
    args.billing.model = Some("dall-e-3");
    args.billing.call_type = Some(CallType::ImageGeneration);
    args.charge.response.image.response = ImageResponseView::Image(&image);
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, dec("0.04"));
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
struct FetchLog {
    calls: AtomicUsize,
    urls: Mutex<Vec<String>>,
}
impl FetchLog {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    fn urls(&self) -> Vec<String> {
        self.urls.lock().unwrap().clone()
    }
    fn record(&self, url: &str) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.urls.lock().unwrap().push(url.to_owned());
    }
}
struct ConfigClient(Arc<FetchLog>);
impl ModelInfoClient for ConfigClient {
    type Error = Infallible;

    fn get(
        &self,
        request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        self.0.record(&request.url);
        ready(Ok(FetchResponse::new(
            200,
            Vec::new(),
            br#"{"max_position_embeddings":4096}"#.to_vec(),
        )))
    }
}
struct PendingClient;
impl ModelInfoClient for PendingClient {
    type Error = Infallible;

    fn get(
        &self,
        _request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        pending()
    }
}
struct GatedClient {
    log: Arc<FetchLog>,
    release: Arc<Notify>,
}
impl ModelInfoClient for GatedClient {
    type Error = Infallible;

    fn get(
        &self,
        request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        self.log.record(&request.url);
        released_response(Arc::clone(&self.release))
    }
}
async fn released_response(release: Arc<Notify>) -> Result<FetchResponse, Infallible> {
    release.notified().await;
    Ok(FetchResponse::new(
        200,
        Vec::new(),
        br#"{"max_position_embeddings":4096}"#.to_vec(),
    ))
}
fn hf_service(capacity: i64) -> (CostService<ProviderFormulas, ConfigClient>, Arc<FetchLog>) {
    let log = Arc::new(FetchLog {
        calls: AtomicUsize::new(0),
        urls: Mutex::new(Vec::new()),
    });
    let client = ConfigClient(Arc::clone(&log));
    (
        configured_service(&AdjustmentSettings::default(), client, capacity),
        log,
    )
}
fn hf_response<'view>(
    usage: &'view Usage,
    hidden: Option<&'view IndexMap<String, Json>>,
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
fn hf_view<'view>(
    usage: &'view Usage,
    hidden: Option<&'view IndexMap<String, Json>>,
) -> ResponseView<'view> {
    let model = "org/model";
    hf_response(usage, hidden, model)
}
fn hf_args<'args>(response: &'args ResponseView<'args>) -> CompletionArgs<'args> {
    let mut inputs = args(response);
    inputs.billing.model = Some("org/model");
    inputs.billing.custom_llm_provider = Some("huggingface");
    inputs
}
async fn soft_charge<Client>(
    service: &CostService<ProviderFormulas, Client>,
    args: &CompletionArgs<'_>,
) -> Decimal
where
    Client: ModelInfoClient + 'static,
{
    let call = Call {
        args,
        counter: &Counter,
    };
    service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap()
}
async fn logged_charge(
    service: &CostService<ProviderFormulas, ConfigClient>,
    args: &CompletionArgs<'_>,
) -> (Decimal, Option<Decimal>) {
    let call = Call {
        args,
        counter: &Counter,
    };
    let mut stored = Stored::default();
    let charge = service
        .completion_cost(&call, &mut clock, Some(&mut stored))
        .await
        .unwrap();
    (charge, stored.0)
}
fn assert_max_tokens<Client>(service: &CostService<ProviderFormulas, Client>, key: &str)
where
    Client: ModelInfoClient,
{
    let record = service
        .lookup
        .effective_model_info(key, Some("huggingface"))
        .unwrap();
    assert!(
        matches!(record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
}
#[tokio::test]
async fn charge_prefetches_hf_metadata() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_max_tokens(&service, "huggingface/org/model");
}
#[tokio::test]
async fn charge_caches_the_config() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = response_cost::<_, Stored, _, _>(&service, &call, Some(false), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(log.calls(), 1);
    soft_charge(&service, &args).await;
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn disabled_cache_keeps_the_soft_record() {
    let (service, log) = hf_service(0);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, Decimal::ZERO);
    let record = service
        .lookup
        .effective_model_info("huggingface/org/model", Some("huggingface"))
        .unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn eviction_leaves_a_soft_record_until_the_next_charge() {
    let (service, log) = hf_service(1);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    soft_charge(&service, &args).await;
    service
        .lookup
        .prefetch_model_info("gpt-4o", Some("openai"), None)
        .await;
    let record = service
        .lookup
        .effective_model_info("huggingface/org/model", Some("huggingface"))
        .unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
    assert_eq!(log.calls(), 1);
    soft_charge(&service, &args).await;
    assert_eq!(log.calls(), 2);
}
#[tokio::test]
async fn absent_billing_model_skips_the_fetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.model = None;
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 0);
}

#[tokio::test]
async fn inferred_provider_prefetches_under_the_price_key() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.model = Some("huggingface/org/model");
    args.billing.custom_llm_provider = None;
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [INFERRED_URL]);
    assert_max_tokens(&service, "org/model");
}

#[tokio::test]
async fn cache_hit_skips_hf_prefetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = response_cost::<_, Stored, _, _>(&service, &call, Some(true), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(log.calls(), 0);
}

#[tokio::test]
async fn provider_cost_header_skips_hf_prefetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let hidden = header();
    let response = hf_view(&usage, Some(&hidden));
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = response_cost::<_, Stored, _, _>(&service, &call, Some(false), &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, dec("0.5"));
    assert_eq!(log.calls(), 0);
}

#[tokio::test]
async fn pending_transport_keeps_the_soft_charge() {
    let service = configured_service(&AdjustmentSettings::default(), PendingClient, 64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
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
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let settled = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .now_or_never()
        .expect("the synchronous charge settles")
        .expect("the mapped model is priced");
    assert_eq!(settled, dec("0.02"));
}

#[tokio::test]
async fn poll_runs_the_prefetch_before_pricing() {
    let log = Arc::new(FetchLog {
        calls: AtomicUsize::new(0),
        urls: Mutex::new(Vec::new()),
    });
    let release = Arc::new(Notify::new());
    let client = GatedClient {
        log: Arc::clone(&log),
        release: Arc::clone(&release),
    };
    let service = configured_service(&AdjustmentSettings::default(), client, 64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let mut context = Context::from_waker(Waker::noop());
    let mut ticker = clock;
    let mut charge = Box::pin(
        service
            .completion_cost::<Stored, _>(&call, &mut ticker, None)
            .into_future(),
    );
    assert!(charge.as_mut().poll(&mut context).is_pending());
    assert_eq!(log.calls(), 1);
    assert!(
        service
            .lookup
            .cache
            .find("huggingface/org/model", Some("huggingface"), None)
            .is_none(),
        "pricing must not run before the config arrives"
    );
    release.notify_one();
    let settled = charge.await.expect("the model is priced");
    assert_eq!(settled, Decimal::ZERO);
    assert_eq!(log.calls(), 1);
    assert_max_tokens(&service, "huggingface/org/model");
}
#[tokio::test]
async fn response_model_selects_the_prefetched_key() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "other/model");
    let args = hf_args(&response);
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(
        log.urls().as_slice(),
        ["https://huggingface.co/huggingface/other/model/raw/main/config.json"]
    );
    assert_max_tokens(&service, "huggingface/other/model");
}

#[tokio::test]
async fn hidden_provider_redirects_the_prefetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let hidden = hidden_fields(r#"{"custom_llm_provider": "huggingface"}"#);
    let response = hf_view(&usage, Some(&hidden));
    let mut args = hf_args(&response);
    args.billing.custom_llm_provider = Some("openai");
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(
        log.urls().as_slice(),
        ["https://huggingface.co/openai/org/model/raw/main/config.json"]
    );
    assert_max_tokens(&service, "openai/org/model");
}

#[tokio::test]
async fn invalid_hidden_fields_skip_the_prefetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let hidden = hidden_fields(r#"{"custom_llm_provider": 5}"#);
    let response = hf_view(&usage, Some(&hidden));
    let args = hf_args(&response);
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 0);
    assert!(log.urls().is_empty());
}

#[tokio::test]
async fn hidden_params_keep_the_prefetched_provider() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let hidden: IndexMap<String, Json> = IndexMap::new();
    let response = hf_view(&usage, Some(&hidden));
    let args = hf_args(&response);
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_max_tokens(&service, "huggingface/org/model");
}

#[tokio::test]
async fn explicit_pricing_drops_the_region_prefix() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.region_name = Some("eu");
    args.billing.custom_pricing = Some(true);
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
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
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
}
fn hf_typed(usage: &Usage, kind: ResponseKind) -> ResponseView<'_> {
    ResponseView::Typed(TypedResponse {
        kind,
        model: Some("org/model"),
        usage: BillingUsage::Chat(usage),
        service_tier: None,
        hidden_params: None,
    })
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
    let response = hf_typed(&usage, kind);
    let mut args = hf_args(&response);
    args.billing.call_type = call_type;
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [INFERRED_URL]);
    assert_max_tokens(&service, "org/model");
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
    let response = hf_typed(&usage, kind);
    let mut args = hf_args(&response);
    args.billing.call_type = call_type;
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 0);
    assert!(log.urls().is_empty());
}
#[tokio::test]
async fn logged_hf_charge_fetches_helper_and_full_records() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 2);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL, EXPLICIT_URL]);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 2);
}
#[tokio::test]
async fn logged_hf_charge_with_custom_tokens_fetches_nothing() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.charge.custom_cost_per_token = Some(CustomCostPerToken {
        input_cost_per_token: dec("0.01"),
        output_cost_per_token: dec("0.02"),
        cache_read_input_token_cost: None,
        cache_creation_cost: None,
    });
    let expected = (dec("0.2"), Some(dec("0.2")));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 0);
    assert!(log.urls().is_empty());
}
#[tokio::test]
async fn logged_hf_charge_with_custom_seconds_fetches_the_full_record() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.charge.custom_cost_per_second = Some(dec("2"));
    args.charge.total_time = Some(dec("2000"));
    let expected = (dec("4"), Some(dec("4")));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 1);
}
#[tokio::test]
async fn together_category_rewrites_the_prefetch_model() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "togethercomputer/example-7b");
    let mut args = hf_args(&response);
    args.billing.model = Some("huggingface/togethercomputer/example-7b");
    args.billing.custom_llm_provider = None;
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [TOGETHER_URL]);
    assert_max_tokens(&service, "together-ai-4.1b-8b");
}
#[tokio::test]
async fn unmapped_replicate_skips_the_prefetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "org/replicate-demo");
    let mut args = hf_args(&response);
    args.billing.model = Some("huggingface/org/replicate-demo");
    args.billing.custom_llm_provider = None;
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 0);
    assert!(log.urls().is_empty());
}
#[rstest]
#[case::search(CallType::Search)]
#[case::async_search(CallType::Asearch)]
#[tokio::test]
async fn search_prefetches_the_provider_category(#[case] call_type: CallType) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "foo");
    let mut args = hf_args(&response);
    args.billing.model = Some("huggingface/foo");
    args.billing.custom_llm_provider = None;
    args.billing.call_type = Some(call_type);
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [SEARCH_URL]);
    assert_max_tokens(&service, "huggingface/search");
}
#[rstest]
#[case::vector_store(CallType::VectorStoreSearch)]
#[case::async_vector_store(CallType::AvectorStoreSearch)]
#[tokio::test]
async fn vector_store_search_skips_hf_prefetch(#[case] call_type: CallType) {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.call_type = Some(call_type);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let _error = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap_err();
    assert_eq!(log.calls(), 0);
}
#[tokio::test]
async fn reported_video_cost_skips_hf_prefetch() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.call_type = Some(CallType::CreateVideo);
    args.charge.response.video_usage = Some(VideoUsage {
        duration_seconds: None,
        video_resolution: None,
        provider_reported_cost_usd: Some(dec("1.5")),
        video_count: None,
    });
    let charge = soft_charge(&service, &args).await;
    assert_eq!(charge, dec("1.5"));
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
    prefetch_for_charge(&service, &args, false).await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [REGIONAL_URL]);
    assert_max_tokens(&service, "huggingface/eu/org/model");
}
#[tokio::test]
async fn logged_hf_charge_without_usage_skips_the_full_record() {
    let (service, log) = hf_service(64);
    let response = ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Chat,
        model: Some("org/model"),
        usage: BillingUsage::Absent,
        service_tier: None,
        hidden_params: None,
    });
    let args = hf_args(&response);
    let expected = (Decimal::ZERO, Some(Decimal::ZERO));
    assert_eq!(logged_charge(&service, &args).await, expected);
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [EXPLICIT_URL]);
}
#[tokio::test]
async fn logged_search_charge_skips_the_full_record() {
    let (service, log) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_response(&usage, None, "foo");
    let mut args = hf_args(&response);
    args.billing.model = Some("huggingface/foo");
    args.billing.custom_llm_provider = None;
    args.billing.call_type = Some(CallType::Search);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let mut stored = Stored::default();
    let _result = service
        .completion_cost(&call, &mut clock, Some(&mut stored))
        .await;
    assert_eq!(log.calls(), 1);
    assert_eq!(log.urls().as_slice(), [SEARCH_URL]);
}
