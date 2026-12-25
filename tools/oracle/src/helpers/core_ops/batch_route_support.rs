use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::io;

use async_trait::async_trait;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::resource_sdk_settings::{Raw, RawSettings, Settings};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_route_support::error::BatchRouteSupportError;
use betterlite_core::api::batch_route_support::input::{BatchRouteSupportInput, FallbackCall};
use betterlite_core::api::batch_route_support::provider::ProviderBatchCreate;
use betterlite_core::api::batch_route_support::result::BatchRouteSupportResult;
use betterlite_core::api::batch_route_support::service::{BatchRouteSupport, PORT_DEADLINE};
use betterlite_core::api::executed_batch_input::provider::FilesApiProbe;
use betterlite_core::api::executed_batch_input::row::proxy_exception_status;
use betterlite_core::api::executed_batch_runner::ports::{RunnerClock, WallTime};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::batches::records::BatchObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde::Deserialize;
use tokio::runtime::Builder;

pub(crate) struct Op;

// One batch-route call the case picks, plus the settings and environment the route reads
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    plan: Plan,
    #[serde(default)]
    litellm_settings: ConfiguredSettings,
    #[serde(default)]
    environment: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    ExecutedBatchRunner,
    OpenaiFallback,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    op: Operation,
    call: Option<FallbackCall>,
}

// the two settings keys the fallback route reads; the environment carries the OPENAI_API_KEY fallback
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredSettings {
    api_key: Option<SecretString>,
    openai_key: Option<SecretString>,
}

// the runner op never creates a batch, so reaching this provider is a case that runs the wrong route
struct UnusedProvider;

impl ProviderBatchCreate for UnusedProvider {
    type Error = io::Error;

    fn create_batch(
        &self,
        _request: serde_json::Map<String, serde_json::Value>,
    ) -> impl Future<Output = Result<BatchObject, io::Error>> + Send {
        ready(Err(io::Error::other(
            "this case does not create a provider batch",
        )))
    }
}

struct NoFilesProxyProbe;

#[async_trait]
impl FilesApiProbe for NoFilesProxyProbe {
    async fn lacks_files_api(&self, _api_base: &str, _api_key: Option<&str>) -> bool {
        false
    }
}

struct FixedClock {
    now: DateTime<Utc>,
    seconds: f64,
}

impl RunnerClock for FixedClock {
    fn wall_time(&self) -> WallTime {
        WallTime {
            seconds: self.seconds,
            whole_seconds: 0,
        }
    }

    fn utc_now(&self) -> DateTime<Utc> {
        self.now
    }

    fn monotonic_seconds(&self) -> f64 {
        self.seconds
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_time().build()?;
        runtime.block_on(answer(input))
    }
}

async fn answer(input: &Input) -> HelperResult {
    let configured = settings(input)?;
    let mut bundled = BundledCatalog::default();
    let catalog = bundled.get();
    let known = BTreeSet::new();
    let custom = BTreeSet::new();
    let context = ResolutionContext {
        catalog: catalog.as_ref(),
        known_model_names: &known,
        custom_providers: &custom,
        environment: &input.environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let clock = FixedClock {
        now: DateTime::UNIX_EPOCH,
        seconds: 0.0,
    };
    let service = BatchRouteSupport {
        settings: &configured,
        provider: &UnusedProvider,
        files: None,
        probe: &NoFilesProxyProbe,
        resolution: &context,
        clock: &clock,
        limits: ApiLimits::default(),
        deadline: PORT_DEADLINE,
    };
    let route_input = planned_input(&input.plan)?;
    answer_value(service.run(&route_input).await)
}

// the two ops the cases pick; the fallback op needs its call record
fn planned_input(plan: &Plan) -> Result<BatchRouteSupportInput, Box<HelperError>> {
    match (plan.op, plan.call.clone()) {
        (Operation::ExecutedBatchRunner, _) => Ok(BatchRouteSupportInput::ExecutedBatchRunner),
        (Operation::OpenaiFallback, Some(call)) => {
            Ok(BatchRouteSupportInput::OpenaiFallback { call })
        }
        (Operation::OpenaiFallback, None) => Err(Box::new(HelperError {
            class: "ValueError".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: "the openai_fallback plan needs a call".to_owned(),
        })),
    }
}

fn settings(input: &Input) -> Result<Settings, Box<HelperError>> {
    let raw = Raw {
        settings: RawSettings {
            api_base: None,
            api_version: None,
            api_key: input.litellm_settings.api_key.clone(),
            openai_key: input.litellm_settings.openai_key.clone(),
            azure_key: None,
            organization: None,
            vertex_project: None,
            vertex_location: None,
        },
    };
    raw.convert(&input.environment).or_config_error()
}

// both case operations answer through a ProxyException or succeed silently, so the raised fields are the whole answer
fn answer_value(
    result: Result<BatchRouteSupportResult, BatchRouteSupportError<io::Error>>,
) -> HelperResult {
    match result {
        Ok(BatchRouteSupportResult::OpenaiFallback) => Ok(serde_json::json!({"raised": null})),
        Ok(other) => Err(Box::new(HelperError {
            class: "ValueError".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: format!("the plan answered {other:?}"),
        })),
        Err(BatchRouteSupportError::Proxy(exception)) => {
            let status = proxy_exception_status(&exception);
            let raised = serde_json::json!({
                "status": status,
                "type": exception.error_type,
                "param": exception.param,
                "code": exception.code,
            });
            Ok(serde_json::json!({"raised": raised}))
        }
        Err(error) => Err(Box::new(HelperError {
            class: "BatchRouteSupportError".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: error.to_string(),
        })),
    }
}
