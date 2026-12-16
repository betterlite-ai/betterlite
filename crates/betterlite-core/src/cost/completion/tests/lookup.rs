use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, pending, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::tool_fees::model_info::Rate;
use betterlite_models::tool_fees::ports::ToolPriceSource as _;

use rstest::rstest;

use super::rig::dec;
use crate::cost::completion::lookup::{CatalogLookup, LookupSettings, NoHfConfig};
use crate::cost::context::ProviderInference as _;
use crate::cost::special::policy::ModelResolver as _;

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
        registry: JSONProviderRegistry::default(),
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

#[tokio::test]
async fn prefetch_fills_hf_metadata() {
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(MODEL, HF, None).await;
    assert_eq!(urls.lock().unwrap().as_slice(), [CONFIG]);
    assert_hf(&catalog, Some(4096));
    let priced = catalog.effective_priced_model(MODEL, HF).unwrap();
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
async fn url_delimiter_skips_fetch() {
    let model = "org/model?revision=main";
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(model, HF, None).await;
    let soft = catalog
        .effective_model_info(model, HF)
        .expect("the refused path answers the soft record");
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
    assert!(urls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn empty_repository_segment_skips_fetch() {
    let model = "org//model";
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(model, HF, None).await;
    let soft = catalog
        .effective_model_info(model, HF)
        .expect("the refused path answers the soft record");
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
    assert!(urls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn too_many_repository_segments_skip_fetch() {
    let model = "a/b/c/d/e/f/g/h/i";
    let (catalog, urls) = mapped();
    catalog.prefetch_model_info(model, HF, None).await;
    let soft = catalog
        .effective_model_info(model, HF)
        .expect("the refused path answers the soft record");
    assert!(matches!(soft.get("max_tokens"), Some(Scalar::Null)));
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

#[tokio::test]
async fn punctuated_repository_name_fetches() {
    let model = "org_1/model.v2-beta";
    let config = "https://huggingface.co/org_1/model.v2-beta/raw/main/config.json";
    let urls = Arc::new(Mutex::new(Vec::new()));
    let catalog = configured(MapHf {
        replies: BTreeMap::from([(
            config.to_owned(),
            br#"{"max_position_embeddings":4096}"#.to_vec(),
        )]),
        urls: Arc::clone(&urls),
    });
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
