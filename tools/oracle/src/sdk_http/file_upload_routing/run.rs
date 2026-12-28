use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::file_upload_routing::Settings;
use betterlite_config::types::Config;
use betterlite_core::api::executed_batch_input::provider::HttpFilesApiProbe;
use betterlite_core::api::file_provider_write::service::FileWrite;
use betterlite_core::api::file_provider_write::{UploadInput, WriteParams};
use betterlite_core::api::file_storage_service::factory::StorageBackendDeps;
use betterlite_core::api::file_storage_service::service::StorageUploadDeps;
use betterlite_core::api::file_upload_routing::executed::ExecutedProbe;
use betterlite_core::api::file_upload_routing::route::{
    RouteDeps, RouteRequest, route_create_file,
};
use betterlite_core::api::managed_file_routes::provider::Provider;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_db::auxiliary_repository::file_content::ManagedFileContentRepository;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::azure_storage_logging::filename::RandomIds;
use betterlite_logging::datadog_logging::clock::SystemClock;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::files::records::{CreatePurpose, FileUpload};
use chrono::Utc;
use serde::Serialize;
use uuid::Uuid;

use super::answer::answer;
use super::catalog::{AllowAll, ClientGetter, MockRouter, NoBalancer, NoProviders};
use super::scan::scan;
use super::{Call, FileSettingArg, Outcome, Step, StepOutcome, UploadStep};
use crate::sdk_http::error::SdkHttpError;
use crate::sdk_http::file_provider_read::case_secrets;
use crate::sdk_http::file_provider_write::providers::OracleProviders;
use crate::sdk_http::file_storage_service::backend_deps;
use crate::sdk_http::result::kinds::SdkResult;
use crate::sdk_http::speech_call::API_BASE_SENTINEL;
use crate::sdk_http::vector_query_embedding::outbound_client;

type Deps<'deps> = RouteDeps<
    'deps,
    MockRouter<'deps>,
    AllowAll,
    OracleProviders,
    ManagedFileContentRepository<'static>,
    NoBalancer,
>;

type Backend = StorageBackendDeps<ManagedFileContentRepository<'static>>;

// what every upload step reaches through the proxy; route_create_file takes storage by value, so each step builds its own
struct Shared<'proxy> {
    router: Option<&'proxy MockRouter<'proxy>>,
    probe: ExecutedProbe<'proxy>,
    expansion: &'proxy ExpansionContext<'proxy>,
    write: &'proxy FileWrite<'proxy, OracleProviders>,
    files: &'proxy Settings,
    principal: &'proxy Principal,
    team_id: Option<&'proxy str>,
}

// the provider resolution and SDK upload the proxy builds at start, over the harness client
pub(super) async fn send(
    call: &Call,
    api_base: &str,
    env: &BTreeMap<String, String>,
) -> Result<SdkResult, SdkHttpError> {
    let loaded = load(call, api_base, env)?;
    let catalog = BundledCatalog::default().get();
    let names = BTreeSet::new();
    let resolution = ResolutionContext {
        catalog: &catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment: env,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let write = FileWrite {
        providers: OracleProviders::new(outbound_client(env)?),
        settings: ResourceSdkSettings::from(&loaded.sections.resource_sdk_settings),
        resolution: &resolution,
        clock: || Utc::now().fixed_offset(),
        call_ids: Uuid::new_v4,
        secrets: case_secrets(env),
    };
    let files = &loaded.sections.file_upload_routing;
    let router = call
        .deployments
        .as_deref()
        .map(|rows| MockRouter { rows, api_base });
    let steps = Box::pin(run_steps(call, router.as_ref(), &write, files, env)).await?;
    Ok(SdkResult::FileUploadRouting {
        value: Box::new(Outcome { steps }),
    })
}

// the config document load hands the loader: no models, the case's files_settings and the batch balancing flag
#[derive(Serialize)]
struct Document {
    model_list: [(); 0],
    files_settings: Option<Vec<FileSettingArg>>,
    litellm_settings: LitellmSettings,
}

#[derive(Serialize)]
struct LitellmSettings {
    #[serde(rename = "enable_loadbalancing_on_batch_endpoints")]
    batch_balancing: Option<bool>,
}

// JSON is YAML, so the case's settings reach the loader as config.yaml would carry them
fn load(
    call: &Call,
    api_base: &str,
    env: &BTreeMap<String, String>,
) -> Result<Config, SdkHttpError> {
    let records: Option<Vec<FileSettingArg>> = call.files_settings.as_ref().map(|records| {
        let resolved = records.iter().map(|record| FileSettingArg {
            custom_llm_provider: record.custom_llm_provider.clone(),
            api_key: record.api_key.clone(),
            api_base: record.api_base.clone().map(|base| {
                if base == API_BASE_SENTINEL {
                    api_base.to_owned()
                } else {
                    base
                }
            }),
        });
        resolved.collect()
    });
    let document = serde_json::to_string(&Document {
        model_list: [],
        files_settings: records,
        litellm_settings: LitellmSettings {
            batch_balancing: call.loadbalancing,
        },
    })
    .map_err(SdkHttpError::Serialize)?;
    ConfigLoader {
        lookup: env.clone(),
    }
    .load(&document)
    .map_err(|error| SdkHttpError::ConfigLoad(Box::new(error)))
}

// the router, its Files API probe and the key every step shares, then each step in order
async fn run_steps(
    call: &Call,
    router: Option<&MockRouter<'_>>,
    write: &FileWrite<'_, OracleProviders>,
    files: &Settings,
    env: &BTreeMap<String, String>,
) -> Result<Vec<StepOutcome>, SdkHttpError> {
    let key = team_key(call.team_id.as_deref())?;
    let principal = principal(key.clone())?;
    let probe = HttpFilesApiProbe {
        getter: ClientGetter(outbound_client(env)?),
    };
    let expansion = ExpansionContext {
        providers: &NoProviders,
        credentials: &CredentialSnapshot::default(),
        deployments: None,
    };
    let shared = Shared {
        router,
        probe: ExecutedProbe {
            probe: &probe,
            context: write.resolution,
        },
        expansion: &expansion,
        write,
        files,
        principal: &principal,
        team_id: call.team_id.as_deref(),
    };
    let mut outcomes = Vec::with_capacity(call.steps.len());
    for step in &call.steps {
        let outcome = match step {
            Step::Upload(upload) => {
                route(
                    upload,
                    &shared,
                    backend_deps(env, None, Arc::new(RandomIds))?,
                )
                .await
            }
            Step::Scan(gate) => scan(gate, &key).await?,
        };
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

// the step's request, keyed as create_file hands it to route_create_file
async fn route(step: &UploadStep, shared: &Shared<'_>, backend: Backend) -> StepOutcome {
    let (clock, ids) = (SystemClock, RandomIds);
    let deps: Deps<'_> = RouteDeps {
        router: shared.router,
        balancer: None,
        grants: &AllowAll,
        probe: shared.probe,
        expansion: shared.expansion,
        write: shared.write,
        storage: StorageUploadDeps {
            backend,
            clock: &clock,
            ids: &ids,
        },
        files: shared.files,
    };
    let request = RouteRequest {
        upload: upload(step),
        principal: shared.principal,
        team_id: shared.team_id,
        target_model_names: &step.target_model_names,
        is_router_model: step.is_router_model,
        router_model: step.router_model.as_deref(),
        custom_llm_provider: Provider::Hint(&step.custom_llm_provider),
        model: step.model.as_deref(),
        target_storage: step.target_storage.as_deref(),
    };
    answer(route_create_file(deps, request).await)
}

// CreateFileRequest(file=..., purpose=...): the caller's kwargs stay absent, and the decorator hands every call a logger
fn upload(step: &UploadStep) -> UploadInput<(), ()> {
    UploadInput {
        file: FileUpload::from(&step.file),
        purpose: CreatePurpose::from(step.purpose),
        expires_after: None,
        custom_llm_provider: None,
        extra_headers: None,
        extra_body: None,
        params: WriteParams {
            api_base: None,
            api_key: None,
            api_version: None,
            organization: None,
            timeout: None,
            request_timeout: None,
            max_retries: None,
            passthrough: None,
            litellm_call_id: None,
            id: None,
            logger: Some(()),
            client: None,
            credentials: None,
        },
    }
}

// a key with only a team and no model list, so every model is in its reach
fn team_key(team_id: Option<&str>) -> Result<UserAPIKeyAuth, SdkHttpError> {
    let team = team_id.map(|team| ("team_id".to_owned(), JsonData::String(team.to_owned())));
    UserAPIKeyAuth::construct(AuthInput::Dict(team.into_iter().collect()))
        .map_err(|error| SdkHttpError::Invalid(error.to_string()))
}

fn principal(key: UserAPIKeyAuth) -> Result<Principal, SdkHttpError> {
    let mut identity: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"scripted","auth_method":"api_key"}"#,
    )
    .map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
    identity.source_key = SourceKey(Some(key));
    Ok(identity)
}
