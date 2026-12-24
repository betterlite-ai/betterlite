#![allow(
    clippy::too_many_lines,
    reason = "the request doubles stay in one place"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::option_primitives::OptionDefaults;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_legacy_models::families::Resolved;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::api::anthropic_beta_config::matrix::BetaMatrix;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog, UnknownFields};
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, NameNormalizers};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::anthropic_results::tool_result::FileBlocks;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::{Hub, builtin_entries};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use chrono::{DateTime, TimeZone as _, Utc};
use indexmap::IndexMap;
use tokio::runtime::Builder;

use crate::bedrock_model_capabilities::ModelInfoLookup;
use crate::claude_invoke::request::{ClaudeInvokeRequest, TransformSources};
use crate::converse_request::{ConverseMessageSettings, ConverseSettings};
use crate::invoke_request::Call;
use crate::invoke_request::defaults::CohereDefaults;
use crate::invoke_request::error::InvokeError;
use crate::invoke_request::families::{Defaults, Families};
use crate::mantle_inputs::region::split_region_prefix;
use crate::model_routes::ParamMap;

const BUNDLED_BETA_CONFIG: &str = include_str!(
    "../../../../betterlite-core/src/api/anthropic_beta_config/anthropic_beta_headers_config.json"
);
const USER_MESSAGES: &str = r#"[{"role":"user","content":"hello"}]"#;
const MODEL_COST: &str = r#"{
    "anthropic.claude-3-5-sonnet-20240620-v1:0": {"litellm_provider": "bedrock"},
    "amazon.nova-pro-v1:0": {"litellm_provider": "bedrock"},
    "twelvelabs.pegasus-1-2-v1:0": {"litellm_provider": "bedrock"},
    "openai.gpt-oss-120b-1:0": {"litellm_provider": "bedrock"}
}"#;
const NORMALIZERS: NameNormalizers = NameNormalizers {
    bedrock_base_model: get_bedrock_base_model,
    bedrock_routing_prefix: strip_bedrock_routing_prefix,
    mantle_region_split: split_region_prefix,
};

pub(super) struct Setup {
    pub(super) classic: Resolved,
    pub(super) cohere: CohereDefaults,
    pub(super) builtin_cache: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            classic: Resolved::default(),
            cohere: CohereDefaults::default(),
            builtin_cache: true,
        }
    }
}

pub(super) struct Outcome {
    pub(super) body: Result<Object, InvokeError<Infallible>>,
    pub(super) optional_params: Object,
    pub(super) litellm_params: Object,
}

impl Outcome {
    pub(super) fn body(&self) -> &Object {
        match &self.body {
            Ok(body) => body,
            Err(error) => panic!("the request should assemble: {error}"),
        }
    }

    pub(super) fn error(&self) -> &InvokeError<Infallible> {
        match &self.body {
            Ok(value) => panic!("the request should fail, got {value:?}"),
            Err(error) => error,
        }
    }
}

pub(super) fn call(model: &str, options: &str, params: &str) -> Call {
    Call {
        model: model.to_owned(),
        messages: serde_json::from_str(USER_MESSAGES).expect("the messages parse"),
        optional_params: serde_json::from_str(options).expect("the options parse"),
        litellm_params: serde_json::from_str(params).expect("the params parse"),
        headers: BTreeMap::new(),
    }
}

pub(super) fn json(source: &str) -> Object {
    serde_json::from_str(source).expect("the expected object parses")
}

pub(super) fn run(call: &mut Call, setup: &Setup) -> Outcome {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the test runtime builds");
    runtime.block_on(assemble(call, setup))
}

fn timestamp() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
        .single()
        .expect("the fixed clock is valid")
}

async fn assemble(call: &mut Call, setup: &Setup) -> Outcome {
    let model_cost: ParamMap = serde_json::from_str(MODEL_COST).expect("the model cost map parses");
    let fixture = Fixture::load(&model_cost);
    let cache = if setup.builtin_cache {
        builtin_entries()
    } else {
        BTreeMap::new()
    };
    let prompts = PromptFactory {
        cache: Mutex::new(cache),
        hub: Hub::Unreachable,
    };
    let mut keys = ModelCostKeys::default();
    let dynamic = NoDynamicMetadata;
    let resolution = fixture.resolution();
    let catalogs = fixture.catalogs();
    let mut environment = fixture.capability_environment(&resolution, &mut keys, &dynamic);
    let blocks = NoFileBlocks;
    let fetcher = RefusingFetcher;
    let new_id = || "generated".to_owned();
    let deps = PromptDeps {
        fetcher: &fetcher,
        blocks: &blocks,
        new_id: &new_id,
    };
    let matrix: BetaMatrix =
        serde_json::from_str(BUNDLED_BETA_CONFIG).expect("the beta matrix parses");
    let option_defaults = OptionDefaults::default();
    let claude = ClaudeInvokeRequest {
        model: "placeholder",
        messages: Vec::new(),
        optional_params: IndexMap::new(),
        litellm_params: IndexMap::new(),
        headers: AnthropicHeaders {
            values: IndexMap::new(),
        },
        defaults: &option_defaults,
        catalog: &fixture.typed,
        default_chat_max_tokens: 4096,
        modify_params: false,
        global_drop_params: false,
    };
    let sources = TransformSources {
        environment: &mut environment,
        catalogs: &catalogs,
        prompts: &deps,
        matrix: &matrix,
        lookup: &fixture.lookup,
        packaged: fixture.packaged.as_ref(),
    };
    let remote = remote();
    let chat_messages: Vec<ChatMessage> = Vec::new();
    let chat_options = Object::new();
    let chat_environment = BTreeMap::<String, String>::new();
    let downloads = RefuseDownloads;
    let openai = ChatContent {
        model: "placeholder",
        messages: &chat_messages,
        optional_params: &chat_options,
        provider: Some("bedrock"),
        api_base: None,
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &chat_environment,
        downloads: &downloads,
    };
    let mut families = Families {
        claude: &claude,
        sources,
        nova_settings: ConverseSettings {
            global_drop: false,
            messages: ConverseMessageSettings {
                modify_params: false,
                neutralize_orphans: false,
            },
            request_metadata: None,
        },
        model_cost: &model_cost,
        remote: &remote,
        openai: &openai,
    };
    let defaults = Defaults {
        classic: &setup.classic,
        cohere: &setup.cohere,
        prompts: &prompts,
        now: timestamp(),
    };
    let body = families.transform_request(call, &defaults).await;
    Outcome {
        body,
        optional_params: call.optional_params.clone(),
        litellm_params: call.litellm_params.clone(),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the model is not mapped")]
pub(super) struct Unmapped;

pub(super) struct NoHfTransport;

impl ModelInfoClient for NoHfTransport {
    type Error = Unmapped;

    fn get(
        &self,
        _request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Unmapped>> + Send {
        ready(Err(Unmapped))
    }
}

pub(super) struct NoFileBlocks;

impl FileBlocks for NoFileBlocks {
    type Failure = Infallible;

    fn file_block(&self, element: &Object) -> Result<Object, Infallible> {
        Ok(element.clone())
    }
}

pub(super) struct NoLookup;

impl ModelInfoLookup for NoLookup {
    type Error = Unmapped;

    fn bedrock_model_info(
        &self,
        _model: &str,
    ) -> impl Future<Output = Result<ModelInfo, Unmapped>> + Send {
        ready(Err(Unmapped))
    }
}

pub(super) struct RefusingFetcher;

impl RemoteMediaFetcher for RefusingFetcher {
    fn convert_url(&self, url: &str) -> impl Future<Output = Result<String, ImageFetchError>> {
        ready(Err(ImageFetchError::Rejected {
            url: url.to_owned(),
        }))
    }

    async fn convert_urls(&self, urls: &[String]) -> Result<Vec<String>, ImageFetchError> {
        for url in urls {
            self.convert_url(url).await?;
        }
        Ok(Vec::new())
    }
}

struct Fixture {
    entries: ModelCostMap,
    typed: ModelCatalog,
    packaged: Arc<ModelCatalog>,
    provider_catalog: Catalog,
    hf: HfConfigClient<NoHfTransport>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    patterns: CandidatePatterns,
    runtime: RawCatalog,
    unlisted: RawCatalog,
    lookup: NoLookup,
}

impl Fixture {
    fn load(model_cost: &ParamMap) -> Self {
        let bytes = serde_json::to_vec(model_cost).expect("the model cost map renders");
        Self {
            entries: ModelCostMap::parse(&bytes).expect("the model cost map parses"),
            typed: ModelCatalog::parse(b"{}", UnknownFields::Warn)
                .expect("an empty catalog parses"),
            packaged: BundledCatalog::default().get(),
            provider_catalog: Catalog::new(),
            hf: HfConfigClient {
                client: NoHfTransport,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            patterns: CandidatePatterns::new().expect("the candidate patterns compile"),
            runtime: serde_json::from_slice(&bytes).expect("the raw catalog parses"),
            unlisted: RawCatalog::new(),
            lookup: NoLookup,
        }
    }

    const fn catalogs(&self) -> CatalogSources<'_> {
        CatalogSources {
            patterns: &self.patterns,
            runtime: &self.runtime,
            packaged: &self.unlisted,
        }
    }

    fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.typed,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

    fn capability_environment<'fixture>(
        &'fixture self,
        resolution: &'fixture ResolutionContext<'fixture>,
        keys: &'fixture mut ModelCostKeys,
        dynamic: &'fixture NoDynamicMetadata,
    ) -> CapabilityEnvironment<'fixture, NoDynamicMetadata, NoHfTransport> {
        CapabilityEnvironment {
            metadata: MetadataEnvironment {
                model_cost: &self.entries.entries,
                vertex: &self.entries.vertex,
                generalizations: &self.packaged.generalizations,
                resolution,
                normalizers: NORMALIZERS,
            },
            keys,
            dynamic,
            hf: &self.hf,
            provider_catalog: &self.provider_catalog,
            provider_generation: 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Refusing;

#[async_trait::async_trait]
impl Resolve for Refusing {
    async fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::other("the resolver refuses every host"))
    }
}

fn remote() -> RemoteImage<Refusing> {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the proxy policy resolves"),
    );
    let client = ProxiedClient::build(base_builder(), &policy, TRANSPORT_LIMITS)
        .expect("the proxied client builds");
    let validator = UrlValidator::new(Refusing, &[], &Verification::Enabled);
    RemoteImage {
        client,
        urls: UserUrlFetcher {
            validator,
            validation: true,
        },
        deadline: TRANSPORT_LIMITS.read_timeout,
        max_download_size_mb: 50.0_f64,
    }
}
