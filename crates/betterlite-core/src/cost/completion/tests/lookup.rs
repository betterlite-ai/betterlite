use super::rig::{args, chat_usage, chat_view, dec, map};
use crate::cost::call_price::model_names::{
    PrefetchTarget, ends_before_breakdown, normalized_usage, select_prefetch_target,
};
use crate::cost::completion::lookup::{CatalogLookup, LookupSettings, NoHfConfig};
use crate::cost::completion::resolver::{MetadataCacheKind, prefetch_target, uses_full_cache};
use crate::cost::completion::tool_source::{RecordedSource, ToolReads, tool_metadata};
use crate::cost::context::ProviderInference as _;
use crate::cost::image_dispatch::policy::ImageResponseView;
use crate::cost::prepare::{BillingTokenCounter, DictionaryResponse, ResponseView, TypedResponse};
use crate::cost::realtime::RealtimeBilling;
use crate::cost::special::policy::ModelResolver as _;
use crate::cost::usage::{BillingUsage, ResponseKind};
use crate::routes::CallType;
use async_trait::async_trait;
use betterlite_config::sections::full_model_metadata::TogetherLimits;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::cost_usage::transcription::{
    TranscriptionTokenDetails, TranscriptionTokens, TranscriptionUsage,
};
use betterlite_models::decisions::Json;
use betterlite_models::decisions::openai::DecisionUsage;
use betterlite_models::decisions::systemone::DecisionsUsage;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::image_cost::ImageBilling;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, NameNormalizers};
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::tool_fees::model_info::Rate;
use betterlite_models::tool_fees::ports::ToolPriceSource as _;
use betterlite_models::usage_sum::Usage as SumUsage;
use betterlite_tokenizer::count::error::CountError;
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, pending, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;
mod json_registry;
mod together;
const CATALOG: &str = r#"{
    "gpt-4o": {
        "litellm_provider": "openai",
        "mode": "chat",
        "input_cost_per_token": 0.001,
        "output_cost_per_token": 0.002
    },
    "tiered-chat": {
        "litellm_provider": "openai",
        "mode": "chat",
        "input_cost_per_token": 0.001,
        "output_cost_per_token": 0.002,
        "tiered_pricing": [
            {"input_cost_per_token": 0.001, "output_cost_per_token": 0.002, "range": [0, 1000]},
            {"input_cost_per_token": 0.003, "output_cost_per_token": 0.004, "range": [1000, 2000]}
        ]
    },
    "tool-priced": {
        "litellm_provider": "openai",
        "mode": "chat",
        "input_cost_per_token": 0.001,
        "output_cost_per_token": 0.002,
        "search_context_cost_per_query": {
            "search_context_size_low": 0.5,
            "search_context_size_medium": 0.75
        },
        "file_search_cost_per_gb_per_day": 1.5,
        "file_search_cost_per_1k_calls": 2.5,
        "vector_store_cost_per_gb_per_day": 3.5,
        "computer_use_input_cost_per_1k_tokens": 4.5,
        "computer_use_output_cost_per_1k_tokens": 5.5
    },
    "openai/container": {
        "litellm_provider": "openai",
        "mode": "chat",
        "input_cost_per_token": 0,
        "output_cost_per_token": 0,
        "code_interpreter_cost_per_session": 6.5
    },
    "together_ai/registry-7b": {
        "litellm_provider": "together_ai",
        "mode": "chat",
        "input_cost_per_token": 0.001,
        "output_cost_per_token": 0.002
    },
    "replicate/llama-7b": {
        "litellm_provider": "replicate",
        "mode": "chat",
        "input_cost_per_token": 0.001,
        "output_cost_per_token": 0.002
    }
}"#;
fn whole(model: &str) -> String {
    model.to_owned()
}
fn unsplit(model: &str) -> (Option<&str>, &str) {
    (None, model)
}
fn lookup() -> CatalogLookup {
    CatalogLookup::new(
        CATALOG.as_bytes(),
        Arc::new(
            ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Warn)
                .expect("the fixture catalog parses"),
        ),
        settings(),
    )
    .expect("the fixture catalog parses")
}
fn settings() -> LookupSettings {
    LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: NameNormalizers {
            bedrock_base_model: whole,
            bedrock_routing_prefix: whole,
            mantle_region_split: unsplit,
        },
    }
}
#[test]
fn an_effective_lookup_resolves_the_provider_prefixed_name() {
    let found = lookup()
        .effective_model_info("openai/gpt-4o", Some("openai"))
        .expect("the prefixed name resolves to the catalog entry");
    assert!(matches!(
        found.get("input_cost_per_token"),
        Some(Scalar::Number(_))
    ));
}
#[test]
fn a_raw_lookup_reads_only_the_exact_key() {
    let lookup = lookup();
    assert!(lookup.raw_cost_map_entry("gpt-4o").is_some());
    assert!(lookup.raw_cost_map_entry("openai/gpt-4o").is_none());
}
#[test]
fn an_unknown_model_comes_back_absent_from_every_lookup() {
    let lookup = lookup();
    assert!(lookup.effective_model_info("no-such-model", None).is_none());
    assert!(
        lookup
            .effective_priced_model("no-such-model", None)
            .is_none()
    );
    assert!(lookup.raw_cost_map_entry("no-such-model").is_none());
}
#[test]
fn a_tiered_entry_decodes_its_tiers_and_a_plain_one_has_none() {
    let lookup = lookup();
    let tiered = lookup
        .effective_priced_model("tiered-chat", Some("openai"))
        .expect("the tiered entry resolves");
    assert_eq!(tiered.tiered_pricing.len(), 2);
    let plain = lookup
        .effective_priced_model("gpt-4o", Some("openai"))
        .expect("the plain entry resolves");
    assert!(plain.tiered_pricing.is_empty());
    assert!(plain.off_peak_pricing.is_none());
    assert!(!plain.off_peak_cache_read_present);
}
// The projection LiteLLM's get_model_info returns keeps the search context and drops the other tool rates.
#[test]
fn the_tool_info_keeps_the_search_context_and_the_projection_drops_the_other_rates() {
    let info = lookup()
        .model_info("tool-priced", Some("openai"))
        .expect("the entry resolves");
    assert_eq!(info.litellm_provider.as_deref(), Some("openai"));
    assert_eq!(info.search_context.low, Rate::Value(dec("0.5")));
    assert_eq!(info.search_context.medium, Rate::Value(dec("0.75")));
    assert_eq!(info.search_context.high, Rate::Absent);
    assert_eq!(info.file_search_per_gb_per_day, Rate::Absent);
    assert_eq!(info.file_search_per_1k_calls, Rate::Absent);
    assert_eq!(info.vector_store_per_gb_per_day, Rate::Absent);
    assert_eq!(info.computer_input_per_1k, Rate::Absent);
    assert_eq!(info.computer_output_per_1k, Rate::Absent);
    assert_eq!(info.code_interpreter_per_session, Rate::Absent);
    let _error = lookup().model_info("no-such-model", None).unwrap_err();
}
#[test]
fn the_container_rate_comes_from_the_providers_container_entry() {
    let lookup = lookup();
    assert_eq!(
        lookup
            .container_session_rate("openai")
            .expect("the entry resolves"),
        Rate::Value(dec("6.5"))
    );
    let _error = lookup.container_session_rate("anthropic").unwrap_err();
}
#[test]
fn a_prefixed_model_resolves_to_its_provider_and_a_blank_one_to_none() {
    let lookup = lookup();
    let resolved = lookup
        .resolve_model("openai/gpt-4o")
        .expect("the prefix names a provider");
    assert_eq!(resolved.model, "gpt-4o");
    assert!(matches!(
        lookup.inferred_provider("openai/gpt-4o"),
        Ok(ProviderIdentity::Known(_))
    ));
    let _error = lookup.inferred_provider("").unwrap_err();
}
const HF: Option<&str> = Some("huggingface");
const MODEL: &str = "org/model";
const CONFIG: &str = "https://huggingface.co/org/model/raw/main/config.json";
struct MapHf {
    replies: BTreeMap<String, Vec<u8>>,
    urls: Arc<Mutex<Vec<String>>>,
}
impl ModelInfoClient for MapHf {
    type Error = NoHfConfig;
    fn get(
        &self,
        request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        assert_eq!(request.timeout, Duration::from_secs(10));
        assert!(request.headers.is_empty());
        self.urls.lock().unwrap().push(request.url.clone());
        ready(
            self.replies
                .get(&request.url)
                .map(|body| FetchResponse::new(200, Vec::new(), body.clone()))
                .ok_or(NoHfConfig),
        )
    }
}
struct PendingHf;
impl ModelInfoClient for PendingHf {
    type Error = NoHfConfig;
    fn get(
        &self,
        _request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        pending()
    }
}
fn configured<Client>(client: Client) -> CatalogLookup<Client>
where
    Client: ModelInfoClient,
{
    CatalogLookup::with_model_info(
        CATALOG.as_bytes(),
        settings(),
        HfConfigClient {
            client,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        },
        ModelInfoCache::new(64),
    )
    .unwrap()
}
fn mapped() -> (CatalogLookup<MapHf>, Arc<Mutex<Vec<String>>>) {
    let urls = Arc::new(Mutex::new(Vec::new()));
    let client = MapHf {
        replies: BTreeMap::from([(
            CONFIG.to_owned(),
            br#"{"max_position_embeddings":4096}"#.to_vec(),
        )]),
        urls: Arc::clone(&urls),
    };
    (configured(client), urls)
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
fn assert_hf(lookup: &dyn PriceLookup, expected: Option<i64>) {
    let record = lookup.effective_model_info(MODEL, HF).unwrap();
    assert!(
        matches!(record.get("litellm_provider"), Some(Scalar::Text(value)) if value == "huggingface")
    );
    assert!(matches!(record.get("mode"), Some(Scalar::Text(value)) if value == "chat"));
    let tokens = match &record["max_tokens"] {
        Scalar::Number(value) => Some(value.as_i64().unwrap()),
        Scalar::Null => None,
        Scalar::Bool(_) | Scalar::Text(_) | Scalar::Object(_) | Scalar::Array(_) => {
            panic!("unexpected token limit")
        }
    };
    assert_eq!(tokens, expected);
}
fn target(model: &str, provider: Option<&str>) -> PrefetchTarget {
    PrefetchTarget {
        model: model.to_owned(),
        provider: provider.map(str::to_owned),
        region: None,
        selected_model: None,
    }
}
fn selected_target(target: PrefetchTarget, call_type: CallType) -> Option<PrefetchTarget> {
    select_prefetch_target(
        &lookup(),
        &ProviderModelSets::default(),
        target,
        call_type,
        &TogetherLimits::default(),
    )
}
#[tokio::test]
async fn prefetch_fills_hf_metadata() {
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(MODEL, HF, None).await;
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
    assert_hf(&catalog, Some(4096));
    let priced = catalog.effective_priced_model(MODEL, HF).unwrap();
    let pending_lookup = configured(PendingHf);
    let filled = catalog.resolved(MODEL, HF).unwrap();
    let pending = pending_lookup.caches(&pending_lookup.model_cost.load());
    pending.cache.remember(MODEL, HF, &filled);
    let retained = pending_lookup.effective_priced_model(MODEL, HF).unwrap();
    let limit = retained.record.get("max_tokens");
    assert!(matches!(limit, Some(Scalar::Number(value)) if value.as_i64() == Some(4096)));
    assert!(
        matches!(priced.record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
}
#[tokio::test]
async fn refusing_transport_stays_soft() {
    let catalog = configured(NoHfConfig);
    catalog.prefetch_model_info(MODEL, HF, None).await;
    assert_hf(&catalog, None);
}
#[tokio::test]
async fn pending_transport_answers_soft() {
    let catalog = configured(PendingHf);
    catalog
        .prefetch_model_info("no-such-model", None, None)
        .await;
    assert_hf(&catalog, None);
    let soft = catalog
        .effective_model_info("huggingface/org/model", None)
        .expect("the inferred Hugging Face provider answers the soft record");
    assert!(
        matches!(soft.get("litellm_provider"), Some(Scalar::Text(value)) if value == "huggingface")
    );
    assert!(matches!(soft.get("mode"), Some(Scalar::Text(value)) if value == "chat"));
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
    assert!(catalog.effective_model_info("unknown", None).is_none());
    assert!(
        catalog
            .effective_model_info("unknown", Some("openai"))
            .is_none()
    );
    assert!(
        catalog
            .effective_model_info("huggingface/org/model", Some("openai"))
            .is_none()
    );
}
#[tokio::test]
async fn second_prefetch_hits_cache() {
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(MODEL, HF, None).await;
    assert_hf(&catalog, Some(4096));
    catalog.prefetch_model_info(MODEL, HF, None).await;
    assert_hf(&catalog, Some(4096));
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
}
#[tokio::test]
async fn mapped_model_needs_no_fetch() {
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info("gpt-4o", None, None).await;
    let record = catalog
        .effective_model_info("gpt-4o", Some("openai"))
        .unwrap();
    assert!(
        matches!(record.get("input_cost_per_token"), Some(Scalar::Number(value)) if value.to_string() == "0.001")
    );
    assert!(urls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn prefetch_uses_the_price_key() {
    let (catalog, urls) = mapped();
    catalog
        .prefetch_model_info("huggingface/huggingface/org/model", HF, None)
        .await;
    catalog
        .prefetch_model_info("huggingface/org/model", None, None)
        .await;
    assert_eq!(
        urls.lock().unwrap().as_slice(),
        ["https://huggingface.co/huggingface/org/model/raw/main/config.json"]
    );
    let inferred_url = "https://huggingface.co/huggingface/org/model/raw/main/config.json";
    let inferred_urls = Arc::new(Mutex::new(Vec::new()));
    let inferred = configured(MapHf {
        replies: BTreeMap::from([(
            inferred_url.to_owned(),
            br#"{"max_position_embeddings":4096}"#.to_vec(),
        )]),
        urls: Arc::clone(&inferred_urls),
    });
    inferred
        .prefetch_model_info("huggingface/org/model", None, None)
        .await;
    assert_eq!(inferred_urls.lock().unwrap().as_slice(), [inferred_url]);
    let record = inferred
        .effective_model_info("huggingface/org/model", HF)
        .expect("the inferred prefetch cached under the resolved provider key");
    assert!(
        matches!(record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
    assert_eq!(inferred_urls.lock().unwrap().as_slice(), [inferred_url]);
}
#[test]
fn resolved_record_keeps_nested_values() {
    let lookup = lookup();
    let tiered_raw = lookup
        .resolved("tiered-chat", Some("openai"))
        .expect("the tiered entry resolves");
    let tiered: BTreeMap<String, Json> =
        serde_json::from_str(tiered_raw.get()).expect("the tiered record parses");
    assert!(matches!(tiered.get("tiered_pricing"), Some(Json::List(tiers)) if tiers.len() == 2));
    let tool_raw = lookup
        .resolved("tool-priced", Some("openai"))
        .expect("the tool entry resolves");
    let tool: BTreeMap<String, Json> =
        serde_json::from_str(tool_raw.get()).expect("the tool record parses");
    assert!(matches!(
        tool.get("search_context_cost_per_query"),
        Some(Json::Object(_))
    ));
}
#[rstest]
#[case::parent_segment("../org/model")]
#[case::inner_parent("org/../model")]
#[case::dot_segment("org/./model")]
#[case::fragment("org/model#section")]
#[case::query("org/model?revision=main")]
#[case::empty_segment("org//model")]
#[case::too_many_segments("a/b/c/d/e/f/g/h/i")]
#[tokio::test]
async fn unsafe_repository_path_skips_fetch(#[case] model: &str) {
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(model, HF, None).await;
    let soft = catalog
        .effective_model_info(model, HF)
        .expect("the refused path answers the soft record");
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
    assert!(
        catalog
            .effective_model_info(model, Some("openai"))
            .is_none()
    );
    assert!(urls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn oversized_repository_segment_skips_fetch() {
    let (catalog, urls) = mapped();
    let model = format!("org/{}", "a".repeat(129));
    catalog.prefetch_model_info(&model, HF, None).await;
    let soft = catalog
        .effective_model_info(&model, HF)
        .expect("the refused path answers the soft record");
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
    assert!(
        catalog
            .effective_model_info(&model, Some("openai"))
            .is_none()
    );
    assert!(urls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn segment_at_limit_fetches() {
    let model = format!("org/{}", "a".repeat(128));
    let config = format!("https://huggingface.co/{model}/raw/main/config.json");
    let urls = Arc::new(Mutex::new(Vec::new()));
    let catalog = configured(MapHf {
        replies: BTreeMap::from([(
            config.clone(),
            br#"{"max_position_embeddings":4096}"#.to_vec(),
        )]),
        urls: Arc::clone(&urls),
    });
    catalog.prefetch_model_info(&model, HF, None).await;
    assert_eq!(urls.lock().unwrap().as_slice(), [config]);
    let record = catalog
        .effective_model_info(&model, HF)
        .expect("the fetched model resolves");
    assert!(
        matches!(record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
}
#[rstest]
#[case::punctuated("org_1/model.v2-beta")]
#[case::eight_segments("a/b/c/d/e/f/g/h")]
#[tokio::test]
async fn punctuated_repository_name_fetches(#[case] model: &str) {
    let (catalog, urls) = mapped();
    let config = format!("https://huggingface.co/{model}/raw/main/config.json");
    catalog.prefetch_model_info(model, HF, None).await;
    assert_eq!(urls.lock().unwrap().as_slice(), [config]);
}
#[tokio::test]
async fn sync_lookup_starts_fetch() {
    let urls = Arc::new(Mutex::new(Vec::new()));
    let catalog = configured(MapHf {
        replies: BTreeMap::new(),
        urls: Arc::clone(&urls),
    });
    let soft = catalog
        .effective_model_info(MODEL, HF)
        .expect("the transport error answers the soft record");
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
}
#[rstest]
#[case::zero(br#"{"max_position_embeddings":0}"#, Some(0))]
#[case::null(br#"{"max_position_embeddings":null}"#, None)]
#[case::malformed(b"not json", None)]
#[tokio::test]
async fn config_limit(#[case] body: &[u8], #[case] expected: Option<i64>) {
    let urls = Arc::new(Mutex::new(Vec::new()));
    let catalog = configured(MapHf {
        replies: BTreeMap::from([(CONFIG.to_owned(), body.to_vec())]),
        urls: Arc::clone(&urls),
    });
    catalog.prefetch_model_info(MODEL, HF, None).await;
    assert_hf(&catalog, expected);
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
}
#[test]
fn full_cache_mirrors_the_helper_cache_limit() {
    let cached = lookup().with_cache(ModelInfoCache::new(7));
    let caches = cached.caches(&cached.model_cost.load());
    assert_eq!(caches.cache.cache_info().maxsize, 7);
    assert_eq!(caches.full_cache.cache_info().maxsize, 7);
    let mapped_catalog = mapped().0;
    let mapped_caches = mapped_catalog.caches(&mapped_catalog.model_cost.load());
    assert_eq!(mapped_caches.cache.cache_info().maxsize, 64);
    assert_eq!(mapped_caches.full_cache.cache_info().maxsize, 64);
}
#[tokio::test]
async fn prefetch_full_fills_only_the_full_cache() {
    let (catalog, urls) = mapped();
    catalog
        .prefetch_with(MetadataCacheKind::Full, &catalog.hf, MODEL, "huggingface")
        .await;
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
    let caches = catalog.caches(&catalog.model_cost.load());
    assert!(caches.cache.find(MODEL, HF, None).is_none());
    assert!(caches.full_cache.find(MODEL, HF, None).is_some());
    let priced = catalog.effective_priced_model(MODEL, HF).unwrap();
    assert!(
        matches!(priced.record.get("max_tokens"), Some(Scalar::Number(value)) if value.as_i64() == Some(4096))
    );
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
    assert_hf(&catalog, Some(4096));
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
}
#[test]
fn search_prefetch_names_follow_the_model_shape() {
    let plain = selected_target(target("foo", Some("huggingface")), CallType::Search)
        .expect("a plain search model uses the provider category");
    assert_eq!(plain.model, "huggingface/search");
    let empty = selected_target(target("foo", None), CallType::Search)
        .expect("a providerless search model keeps its name");
    assert_eq!(empty.model, "foo");
    let path = selected_target(target("org/model", Some("huggingface")), CallType::Asearch)
        .expect("a repository path keeps its name");
    assert_eq!(path.model, "org/model");
}
#[test]
fn together_targets_follow_the_cost_branches() {
    let computer = selected_target(
        target("togethercomputer/example-7b", None),
        CallType::Completion,
    )
    .expect("a togethercomputer model is selected");
    assert_eq!(computer.model, "together-ai-4.1b-8b");
    let oversized = "togethercomputer/example-9223372036854775808b-7b";
    let original = selected_target(target(oversized, HF), CallType::Completion).unwrap();
    assert_eq!(original.model, oversized);
    let named = selected_target(target("together_ai/example-7b", None), CallType::Completion)
        .expect("a together_ai model is selected");
    assert_eq!(named.model, "together-ai-4.1b-8b");
    let embedding = selected_target(
        target("togethercomputer/embed-100m", None),
        CallType::Embedding,
    )
    .expect("an embedding call uses the embedding table");
    assert_eq!(embedding.model, "together-ai-embedding-up-to-150m");
    let plain = selected_target(
        target("org/llama-7b", Some("huggingface")),
        CallType::Completion,
    )
    .expect("a non-together model is selected");
    assert_eq!(plain.model, "org/llama-7b");
    let registry = selected_target(
        target("together_ai/registry-7b", Some("together_ai")),
        CallType::Completion,
    )
    .expect("a registry priced together model keeps its name");
    assert_eq!(registry.model, "together_ai/registry-7b");
}
#[test]
fn replicate_targets_follow_the_cost_branches() {
    let catalogued = selected_target(
        target("replicate/llama-7b", Some("replicate")),
        CallType::Completion,
    )
    .expect("a catalogued replicate model keeps its target");
    assert_eq!(catalogued.model, "replicate/llama-7b");
    let unmapped = selected_target(
        target("org/replicate-demo", Some("replicate")),
        CallType::Completion,
    );
    assert!(unmapped.is_none());
}
#[test]
fn response_usage_present_reads_each_response_shape() {
    let usage = chat_usage(10, 5);
    let absent = typed_usage(ResponseKind::Chat, BillingUsage::Absent);
    let null = ResponseView::Dictionary(DictionaryResponse {
        model: None,
        usage: BillingUsage::Null,
        service_tier: None,
    });
    let dictionary = ResponseView::Dictionary(DictionaryResponse {
        model: None,
        usage: BillingUsage::Chat(&usage),
        service_tier: None,
    });
    let chat = chat_view(&usage, None, None);
    let realtime_record = RealtimeBilling {
        results: Vec::new(),
        usage: SumUsage::default(),
        service_tier: None,
    };
    let realtime = ResponseView::Realtime {
        record: &realtime_record,
        usage: &usage,
    };
    assert!(normalized_usage(&args(Some(&absent))).is_none());
    assert!(normalized_usage(&args(Some(&null))).is_none());
    assert!(normalized_usage(&args(Some(&ResponseView::Other))).is_none());
    assert!(normalized_usage(&args(None)).is_none());
    assert!(normalized_usage(&args(Some(&dictionary))).is_some());
    assert!(normalized_usage(&args(Some(&chat))).is_some());
    assert!(normalized_usage(&args(Some(&realtime))).is_some());
}
#[test]
fn ends_before_breakdown_stops_protocol_and_video_calls() {
    let usage = chat_usage(10, 5);
    let chat = chat_view(&usage, None, None);
    let normal = args(Some(&chat));
    assert!(!ends_before_breakdown(&normal, CallType::Completion));
    assert!(ends_before_breakdown(&normal, CallType::SendMessage));
    assert!(ends_before_breakdown(&normal, CallType::AsendMessage));
    assert!(ends_before_breakdown(&normal, CallType::CallMcpTool));
    assert!(ends_before_breakdown(&normal, CallType::CreateVideo));
    assert!(ends_before_breakdown(&normal, CallType::AcreateVideo));
    assert!(ends_before_breakdown(&normal, CallType::VideoEdit));
    assert!(ends_before_breakdown(&normal, CallType::AvideoEdit));
    assert!(ends_before_breakdown(&normal, CallType::VideoRemix));
    assert!(ends_before_breakdown(&normal, CallType::AvideoRemix));
    assert!(ends_before_breakdown(&normal, CallType::Search));
    assert!(ends_before_breakdown(&normal, CallType::Asearch));
    assert!(ends_before_breakdown(&normal, CallType::VectorStoreSearch));
    assert!(ends_before_breakdown(&normal, CallType::AvectorStoreSearch));
}
#[test]
fn ends_before_breakdown_handles_realtime() {
    let usage = chat_usage(10, 5);
    let chat = chat_view(&usage, None, None);
    let realtime_record = RealtimeBilling {
        results: Vec::new(),
        usage: SumUsage::default(),
        service_tier: None,
    };
    let realtime = ResponseView::Realtime {
        record: &realtime_record,
        usage: &usage,
    };
    assert!(ends_before_breakdown(
        &args(Some(&realtime)),
        CallType::PrivateArealtime
    ));
    assert!(!ends_before_breakdown(
        &args(Some(&realtime)),
        CallType::Completion
    ));
    assert!(!ends_before_breakdown(
        &args(Some(&chat)),
        CallType::PrivateArealtime
    ));
}
#[test]
fn ends_before_breakdown_handles_images() {
    let usage = chat_usage(10, 5);
    let chat = chat_view(&usage, None, None);
    let image_billing = ImageBilling {
        image_count: 1,
        size: None,
        quality: None,
        usage: None,
    };
    let mut image_args = args(Some(&chat));
    image_args.charge.response.image.response = ImageResponseView::Image(&image_billing);
    assert!(ends_before_breakdown(
        &image_args,
        CallType::ImageGeneration
    ));
    assert!(!ends_before_breakdown(&image_args, CallType::Completion));
    image_args.charge.passthrough_image = true;
    assert!(ends_before_breakdown(&image_args, CallType::Completion));
    image_args.charge.response.image.response = ImageResponseView::Other;
    assert!(!ends_before_breakdown(
        &image_args,
        CallType::ImageGeneration
    ));
}
fn typed_usage(kind: ResponseKind, usage: BillingUsage<'_>) -> ResponseView<'_> {
    ResponseView::Typed(TypedResponse {
        kind,
        model: None,
        usage,
        service_tier: None,
        hidden_params: None,
    })
}
#[test]
fn response_usage_present_normalizes_transcription_usage() {
    let duration = TranscriptionUsage::Duration { seconds: 12.5_f64 };
    let tokens = TranscriptionUsage::Tokens(Box::new(TranscriptionTokens {
        input_tokens: 10,
        output_tokens: 5,
        total_tokens: 15,
        input_token_details: TranscriptionTokenDetails {
            audio_tokens: 10,
            text_tokens: 0,
        },
    }));
    let duration_view = typed_usage(
        ResponseKind::Transcription,
        BillingUsage::Transcription(&duration),
    );
    let tokens_view = typed_usage(
        ResponseKind::Transcription,
        BillingUsage::Transcription(&tokens),
    );
    let dictionary = ResponseView::Dictionary(DictionaryResponse {
        model: None,
        usage: BillingUsage::Transcription(&duration),
        service_tier: None,
    });
    assert!(normalized_usage(&args(Some(&duration_view))).is_none());
    assert!(normalized_usage(&args(Some(&tokens_view))).is_some());
    assert!(normalized_usage(&args(Some(&dictionary))).is_none());
}
#[test]
fn response_usage_present_normalizes_decisions_usage() {
    let ir: DecisionsUsage = serde_json::from_str(
        r#"{"input_tokens":9,"output_tokens":4,"cached_tokens":2,"cache_write_tokens":1}"#,
    )
    .expect("parses");
    let openai: DecisionUsage =
        serde_json::from_str(r#"{"input_tokens":9,"output_tokens":4,"total_tokens":13}"#)
            .expect("parses");
    let ir_view = typed_usage(ResponseKind::DecisionsIr, BillingUsage::DecisionsIr(&ir));
    let openai_view = typed_usage(
        ResponseKind::DecisionsOpenAi,
        BillingUsage::DecisionsOpenAi(&openai),
    );
    let absent = typed_usage(ResponseKind::DecisionsIr, BillingUsage::Absent);
    let mismatched = typed_usage(ResponseKind::Chat, BillingUsage::DecisionsIr(&ir));
    assert!(normalized_usage(&args(Some(&ir_view))).is_some());
    assert!(normalized_usage(&args(Some(&openai_view))).is_some());
    assert!(normalized_usage(&args(Some(&absent))).is_none());
    assert!(normalized_usage(&args(Some(&mismatched))).is_none());
}
#[rstest]
#[case::speech(CallType::Speech)]
#[case::async_speech(CallType::Aspeech)]
#[case::rerank(CallType::Rerank)]
#[case::async_rerank(CallType::Arerank)]
#[case::ocr(CallType::Ocr)]
#[case::async_ocr(CallType::Aocr)]
#[case::batch(CallType::RetrieveBatch)]
#[case::async_batch(CallType::AretrieveBatch)]
#[case::transcription(CallType::Transcription)]
#[case::async_transcription(CallType::Atranscription)]
fn full_model_pricing_uses_the_full_cache(#[case] call_type: CallType) {
    assert!(uses_full_cache(call_type));
}
#[rstest]
#[case::completion(CallType::Completion)]
#[case::search(CallType::Search)]
#[case::image(CallType::ImageGeneration)]
fn other_calls_use_the_helper_cache(#[case] call_type: CallType) {
    assert!(!uses_full_cache(call_type));
}
#[test]
fn tool_billing_reads_model_info_for_builtin_tools() {
    let web = r#"{"other":{"usage":{"server_tool_use":{"web_search_requests":1}}}}"#;
    let file = r#"{"responses":{"output":[{"attribute":{"type":"file_search_call"}}]}}"#;
    let search = r#"{"responses":{"output":[{"attribute":{"type":"web_search_call"}}]}}"#;
    let mut inputs = args(None);
    assert!(tool_metadata(&inputs, "huggingface", None).is_none());
    assert!(matches!(
        tool_metadata(&inputs, "azure", None),
        Some(MetadataCacheKind::Full)
    ));
    inputs.charge.tools.response = serde_json::from_str(web).unwrap();
    assert!(matches!(
        tool_metadata(&inputs, "huggingface", None),
        Some(MetadataCacheKind::Tool)
    ));
    inputs.charge.tools.response = serde_json::from_str(search).unwrap();
    assert!(matches!(
        tool_metadata(&inputs, "openai", None),
        Some(MetadataCacheKind::Tool)
    ));
    inputs.charge.tools.response = serde_json::from_str(file).unwrap();
    assert!(matches!(
        tool_metadata(&inputs, "openai", None),
        Some(MetadataCacheKind::Full)
    ));
}
#[rstest]
#[case::positive(1, true)]
#[case::zero(0, false)]
#[case::negative(-1, false)]
fn server_search_counts_need_positive_calls(#[case] count: i64, #[case] expected: bool) {
    let inputs = args(None);
    let mut usage = chat_usage(1, 0);
    usage.extras = map(&format!(
        r#"{{"server_side_tool_usage_details":{{"web_search_calls":{count}}}}}"#
    ));
    assert_eq!(
        tool_metadata(&inputs, "openai", Some(&usage)).is_some(),
        expected
    );
    usage.prompt_tokens_details = Some(map(r#"{"web_search_requests":0}"#));
    assert!(tool_metadata(&inputs, "openai", Some(&usage)).is_some());
}
#[tokio::test]
async fn a_soft_sync_read_cannot_mask_a_later_download() {
    let (catalog, urls) = mapped();
    let lookup = lookup().with_cache(ModelInfoCache::new(1));
    let soft = lookup.effective_priced_model(MODEL, HF).unwrap();
    assert!(matches!(soft.record.get("max_tokens"), Some(Scalar::Null)));
    let caches = lookup.caches(&lookup.model_cost.load());
    assert!(caches.full_cache.find(MODEL, HF, None).is_none());
    lookup
        .prefetch_with(MetadataCacheKind::Full, &catalog.hf, MODEL, "huggingface")
        .await;
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
    assert_hf(&lookup, Some(4096));
}
#[tokio::test]
async fn priced_catalog_reads_populate_the_full_cache() {
    let catalog = lookup().with_cache(ModelInfoCache::new(1));
    let provider = Some("openai");
    catalog.prefetch_model_info("gpt-4o", provider, None).await;
    catalog.effective_priced_model("gpt-4o", provider).unwrap();
    let caches = catalog.caches(&catalog.model_cost.load());
    let entry = caches.full_cache.find("gpt-4o", Some("openai"), None);
    assert!(entry.is_some());
    assert!(caches.cache.find("gpt-4o", Some("openai"), None).is_some());
}
#[tokio::test]
async fn unresolved_base_model_prefetches_the_hugging_face_fallback() {
    let usage = chat_usage(10, 5);
    let response = chat_view(&usage, None, None);
    let mut call = args(Some(&response));
    call.billing.model = Some("huggingface/org/model");
    call.billing.custom_llm_provider = None;
    call.billing.base_model = Some("openai");
    let source = lookup();
    let resolved = prefetch_target(&source, &call.billing, &Counter)
        .await
        .expect("the billing model fallback resolves");
    assert_eq!(resolved.model, MODEL);
    assert_eq!(resolved.provider.as_deref(), HF);
    let (catalog, urls) = mapped();
    catalog
        .prefetch_with(
            MetadataCacheKind::Full,
            &catalog.hf,
            &resolved.model,
            "huggingface",
        )
        .await;
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
}
#[test]
fn recorded_source_records_model_reads_and_forwards_container_rates() {
    let source = lookup();
    let reads = Arc::new(ToolReads::default());
    let recorded = RecordedSource {
        source: &source,
        reads: Arc::clone(&reads),
    };
    let info = recorded.model_info("tool-priced", Some("openai")).unwrap();
    assert_eq!(info.litellm_provider.as_deref(), Some("openai"));
    assert_eq!(reads.winner().unwrap().0, "tool-priced");
    assert_eq!(reads.winner().unwrap().1.as_deref(), Some("openai"));
    let rate = recorded.container_session_rate("openai").unwrap();
    assert_eq!(rate, Rate::Value(dec("6.5")));
}
#[test]
fn tool_reads_keep_the_first_provider_but_follow_a_new_model() {
    let reads = ToolReads::default();
    reads.record("gpt-4o", Some("openai"));
    reads.record("gpt-4o", None);
    assert_eq!(reads.winner().unwrap().1.as_deref(), Some("openai"));
    reads.record("other", None);
    assert_eq!(reads.winner(), Some(("other".to_owned(), None)));
}
const SWAPPED: &str = r#"{
    "gpt-4o": {
        "litellm_provider": "openai",
        "mode": "chat",
        "input_cost_per_token": 0.003,
        "output_cost_per_token": 0.004
    }
}"#;
fn snapshot(map: &str) -> Arc<CatalogSnapshot> {
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(map.as_bytes(), UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(map.as_bytes()).unwrap()),
        provenance: CatalogProvenance::default(),
    })
}
fn input_price(lookup: &CatalogLookup, model: &str) -> Option<String> {
    let record = lookup.effective_model_info(model, Some("openai"))?;
    let Some(Scalar::Number(value)) = record.get("input_cost_per_token") else {
        return None;
    };
    Some(value.to_string())
}
#[test]
fn live_lookup_answers_from_a_swapped_map() {
    let store = Arc::new(CatalogStore::from(snapshot(CATALOG)));
    let lookup = CatalogLookup::live(Arc::clone(&store), settings());
    assert_eq!(input_price(&lookup, "gpt-4o").as_deref(), Some("0.001"));
    store.store(snapshot(SWAPPED));
    assert_eq!(input_price(&lookup, "gpt-4o").as_deref(), Some("0.003"));
    let raw = lookup.raw_cost_map_entry("gpt-4o").unwrap();
    assert!(
        matches!(raw.get("input_cost_per_token"), Some(Scalar::Number(value)) if value.to_string() == "0.003")
    );
}
#[test]
fn live_lookup_unmaps_a_model_only_in_the_old_map() {
    let store = Arc::new(CatalogStore::from(snapshot(CATALOG)));
    let lookup = CatalogLookup::live(Arc::clone(&store), settings());
    assert!(
        lookup
            .effective_model_info("tiered-chat", Some("openai"))
            .is_some()
    );
    store.store(snapshot(SWAPPED));
    assert!(
        lookup
            .effective_model_info("tiered-chat", Some("openai"))
            .is_none()
    );
    assert!(lookup.raw_cost_map_entry("tiered-chat").is_none());
}
#[tokio::test]
async fn live_lookup_starts_empty_caches_after_a_swap() {
    let store = Arc::new(CatalogStore::from(snapshot(CATALOG)));
    let lookup =
        CatalogLookup::live(Arc::clone(&store), settings()).with_cache(ModelInfoCache::new(8));
    lookup
        .prefetch_model_info("gpt-4o", Some("openai"), None)
        .await;
    let before = lookup.caches(&store.load());
    assert!(before.cache.find("gpt-4o", Some("openai"), None).is_some());
    store.store(snapshot(SWAPPED));
    let after = lookup.caches(&store.load());
    assert!(after.cache.find("gpt-4o", Some("openai"), None).is_none());
    assert_eq!(after.cache.cache_info().maxsize, 8);
    assert_eq!(input_price(&lookup, "gpt-4o").as_deref(), Some("0.003"));
}
