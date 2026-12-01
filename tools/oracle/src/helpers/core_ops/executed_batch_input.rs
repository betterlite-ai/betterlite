use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::request_body_safety::{FormMetadataExtractor, ModelGrantLookup, ModelGrants};
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::executed_batch_input::input::{
    ExecutedBatchInputCall, ExecutedBatchInputInput,
};
use betterlite_core::api::executed_batch_input::provider::FilesApiProbe;
use betterlite_core::api::executed_batch_input::result::ExecutedBatchInputResult;
use betterlite_core::api::executed_batch_input::service::ExecutedBatchInput;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

pub(crate) struct Op;

// One executed-batch call plus the dependencies the case scripts, each consumed in order
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    call: ExecutedBatchInputCall,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    probes: Vec<bool>,
    #[serde(default)]
    router_credentials: Vec<Option<JsonObject>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Credentials {
        model: String,
        team_id: Option<String>,
    },
    Probe {
        api_base: String,
        api_key: Option<String>,
    },
}

#[derive(Serialize)]
struct Output {
    result: ExecutedBatchInputResult,
    events: Vec<Event>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build().or_value_error()?;
        runtime.block_on(run_call(input))
    }
}

async fn run_call(input: &Input) -> HelperResult {
    let mut bundled = BundledCatalog::default();
    let catalog = bundled.get();
    let log = Arc::new(Mutex::new(Vec::new()));
    let source = ScriptedSource {
        credentials: Mutex::new(VecDeque::from(input.router_credentials.clone())),
        log: Arc::clone(&log),
    };
    let probe = ScriptedProbe {
        answers: Mutex::new(VecDeque::from(input.probes.clone())),
        log: Arc::clone(&log),
    };
    let result = run_service(input, catalog.as_ref(), &source, &probe).await?;
    let events = log.lock().unwrap_or_else(PoisonError::into_inner).clone();
    serde_json::to_value(Output { result, events }).or_value_error()
}

async fn run_service(
    input: &Input,
    catalog: &ModelCatalog,
    source: &ScriptedSource,
    probe: &ScriptedProbe,
) -> Result<ExecutedBatchInputResult, Box<HelperError>> {
    let known = BTreeSet::new();
    let custom = BTreeSet::new();
    let context = ResolutionContext {
        catalog,
        known_model_names: &known,
        custom_providers: &custom,
        environment: &input.env,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let grants = NoGrants;
    let metadata = NoMetadata;
    let allowed_hosts: [AllowedDestination; 0] = [];
    let service = ExecutedBatchInput {
        credentials: source,
        probe,
        resolution: &context,
        grants: &grants,
        metadata: &metadata,
        allowed_hosts: &allowed_hosts,
        max_fallbacks: 0,
        limits: ApiLimits::default(),
    };
    service
        .run(&ExecutedBatchInputInput {
            call: input.call.clone(),
        })
        .await
        .or_value_error()
}

struct ScriptedSource {
    credentials: Mutex<VecDeque<Option<JsonObject>>>,
    log: Arc<Mutex<Vec<Event>>>,
}

impl CredentialSource for ScriptedSource {
    type Error = Infallible;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Self::Error> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Event::Credentials {
                model: model_id.to_owned(),
                team_id: team_id.map(str::to_owned),
            });
        Ok(self
            .credentials
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .flatten())
    }
}

struct ScriptedProbe {
    answers: Mutex<VecDeque<bool>>,
    log: Arc<Mutex<Vec<Event>>>,
}

#[async_trait]
impl FilesApiProbe for ScriptedProbe {
    async fn lacks_files_api(&self, api_base: &str, api_key: Option<&str>) -> bool {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Event::Probe {
                api_base: api_base.to_owned(),
                api_key: api_key.map(str::to_owned),
            });
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(false)
    }
}

#[derive(Debug)]
struct NoGrants;

impl ModelGrantLookup for NoGrants {
    fn grants(&self, _model_group: &str) -> ModelGrants<'_> {
        ModelGrants::Absent
    }
}

#[derive(Debug)]
struct NoMetadata;

impl FormMetadataExtractor for NoMetadata {
    fn top_level_names(&self, _form_data: &JsonObject, _prefix: &str) -> Vec<String> {
        Vec::new()
    }
}
