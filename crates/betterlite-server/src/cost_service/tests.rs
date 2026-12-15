#![cfg(test)]

use std::future::{Future, pending, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::str::FromStr as _;
use std::time::{SystemTime, UNIX_EPOCH};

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
use betterlite_core::cost::special::replicate::ReplicateStamps;
use betterlite_core::cost::special::request::{ImageParts, LoggingView, TranscriptionDuration};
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
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_tokenizer::count::error::CountError;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::server::shared_state::shared;
use crate::state::cost_service::Slot;

use super::response::response_cost;
use super::{Call, CostService, Policies};

const CATALOG: &str = r#"{
    "gpt-4o": {
        "litellm_provider": "openai",
        "mode": "chat",
        "input_cost_per_token": 0.001,
        "output_cost_per_token": 0.002
    },
    "dall-e-3": {
        "litellm_provider": "openai",
        "mode": "image_generation",
        "input_cost_per_token": 0,
        "output_cost_per_token": 0,
        "input_cost_per_image": 0.04
    }
}"#;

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

fn view<'view>(
    usage: &'view Usage,
    hidden_params: Option<&'view IndexMap<String, Json>>,
) -> ResponseView<'view> {
    ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Chat,
        model: Some("gpt-4o"),
        usage: BillingUsage::Chat(usage),
        service_tier: None,
        hidden_params,
    })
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

fn header() -> IndexMap<String, Json> {
    let found: Json = serde_json::from_str(
        r#"{"additional_headers": {"llm_provider-x-litellm-response-cost": 0.5}}"#,
    )
    .expect("the fixture is JSON");
    let Json::Object(fields) = found else {
        panic!("the fixture is an object");
    };
    fields
}

#[tokio::test]
async fn a_chat_call_is_priced_through_the_effective_lookup() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let response = view(&usage, None);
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
    let response = view(&usage, None);
    let args = args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, dec("0.01"));
}

#[tokio::test]
async fn a_cache_hit_costs_nothing() {
    let service = service(&AdjustmentSettings::default());
    let usage = usage(10, 5);
    let response = view(&usage, None);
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
    let response = view(&usage, Some(&hidden));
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
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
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
    assert_eq!(service.lookup.cache_info().maxsize, 7);
}

fn transport() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

struct ConfigClient(Arc<AtomicUsize>);

impl ModelInfoClient for ConfigClient {
    type Error = Infallible;

    fn get(
        &self,
        request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        assert_eq!(
            request.url,
            "https://huggingface.co/org/model/raw/main/config.json"
        );
        self.0.fetch_add(1, Ordering::SeqCst);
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

fn hf_service(
    capacity: i64,
) -> (
    CostService<ProviderFormulas, ConfigClient>,
    Arc<AtomicUsize>,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let client = ConfigClient(Arc::clone(&calls));
    (
        configured_service(&AdjustmentSettings::default(), client, capacity),
        calls,
    )
}

fn hf_view<'view>(
    usage: &'view Usage,
    hidden: Option<&'view IndexMap<String, Json>>,
) -> ResponseView<'view> {
    ResponseView::Typed(TypedResponse {
        kind: ResponseKind::Chat,
        model: Some("org/model"),
        usage: BillingUsage::Chat(usage),
        service_tier: None,
        hidden_params: hidden,
    })
}

fn hf_args<'args>(response: &'args ResponseView<'args>) -> CompletionArgs<'args> {
    let mut inputs = args(response);
    inputs.billing.model = Some("org/model");
    inputs.billing.custom_llm_provider = Some("huggingface");
    inputs
}

#[tokio::test]
async fn charge_prefetches_hf_metadata() {
    let (service, calls) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let record = service
        .lookup
        .effective_model_info("org/model", Some("huggingface"))
        .unwrap();
    assert!(
        matches!(record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
}

#[tokio::test]
async fn charge_caches_the_config() {
    let (service, calls) = hf_service(64);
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
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disabled_cache_keeps_the_soft_record() {
    let (service, calls) = hf_service(0);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, Decimal::ZERO);
    let record = service
        .lookup
        .effective_model_info("org/model", Some("huggingface"))
        .unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn eviction_leaves_a_soft_record_until_the_next_charge() {
    let (service, calls) = hf_service(1);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let args = hf_args(&response);
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    service
        .lookup
        .prefetch_model_info("gpt-4o", Some("openai"), None)
        .await;
    let record = service
        .lookup
        .effective_model_info("org/model", Some("huggingface"))
        .unwrap();
    assert!(matches!(record.get("max_tokens"), Some(Scalar::Null)));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn absent_billing_model_skips_the_fetch() {
    let (service, calls) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.model = None;
    service.prefetch_model_info(&args.billing).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn inferred_provider_prefetches_under_the_price_key() {
    let (service, calls) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.billing.model = Some("huggingface/org/model");
    args.billing.custom_llm_provider = None;
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, Decimal::ZERO);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let record = service
        .lookup
        .effective_model_info("org/model", Some("huggingface"))
        .expect("the prefetch caches the record under the pricing key");
    assert!(
        matches!(record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
}

#[tokio::test]
async fn cache_hit_skips_hf_prefetch() {
    let (service, calls) = hf_service(64);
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
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn provider_cost_header_skips_hf_prefetch() {
    let (service, calls) = hf_service(64);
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
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn custom_token_rates_skip_hf_prefetch() {
    let (service, calls) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.charge.custom_cost_per_token = Some(CustomCostPerToken {
        input_cost_per_token: dec("0.01"),
        output_cost_per_token: dec("0.02"),
        cache_read_input_token_cost: None,
        cache_creation_cost: None,
    });
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, dec("0.2"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn custom_second_rate_skips_hf_prefetch() {
    let (service, calls) = hf_service(64);
    let usage = usage(10, 5);
    let response = hf_view(&usage, None);
    let mut args = hf_args(&response);
    args.charge.custom_cost_per_second = Some(dec("2"));
    args.charge.total_time = Some(dec("2000"));
    let call = Call {
        args: &args,
        counter: &Counter,
    };
    let charge = service
        .completion_cost::<Stored, _>(&call, &mut clock, None)
        .await
        .unwrap();
    assert_eq!(charge, dec("4"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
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
