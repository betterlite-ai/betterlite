use betterlite_models::model_registration::JsonObject;
use std::{
    error::Error,
    sync::{Arc, PoisonError, Weak},
};

use async_trait::async_trait;
use betterlite_config::tls::TlsPolicyError;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_env::EnvError;
use betterlite_error::facts::ResponseFacts;
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_models::call_helpers::headers::provider_response_headers;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::{
    CatalogTables, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_sdk::call_wrapper::error::{class_status, plain_error};
use betterlite_server_management::health_check_entry::ports::ProviderResolver;
use betterlite_server_management::health_check_entry::{
    HealthCheckEntry, HealthCheckFailure, HealthCheckOutcome, HealthEntryError,
};
use betterlite_server_management::health_cycle::ports::{
    ProbeFailure, ProbeRequest, ProbeResponse, ProviderHealth,
};
use betterlite_server_management::health_probe_modes::calls::HealthProbeReply;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_management::health_probe_modes::params::HealthProbeParams;
use betterlite_server_ops::health_native_backend::backend::NativeHealthBackend;
use betterlite_server_ops::health_native_backend::wiring::{
    HealthEntryDeps, build_health_check_entry,
};
use chrono::Utc;
use uuid::Uuid;

use crate::app::health::probes::{DirectProbes, diagnostics::ChatProbe};
use crate::app::inference::router_completion::{RouterPortError, router_completion};
use crate::app::pass_through::routes::deps::runtime::ServicePrices;
use crate::health_status_routes::state::{CycleCatalog, LiveHealth};
use crate::state::ServerState;

mod images;
mod ocr;
mod realtime;
mod sdk;
mod tests;

#[derive(Debug, thiserror::Error)]
pub(super) enum BuildError {
    #[error("the health probe cannot initialize chat")]
    Chat(#[from] RouterPortError),
    #[error("the health probe cannot read pricing")]
    Prices,
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
}

#[derive(Debug, thiserror::Error)]
#[error("the {0} mode has no available direct health probe")]
struct Unavailable(&'static str);

pub(crate) fn unclassified<Source>(source: Source) -> HealthProbeError
where
    Source: Error + Send + Sync + 'static,
{
    let message = source.to_string();
    HealthProbeError::Backend {
        class: plain_error(&message),
        message,
        source: Box::new(source),
    }
}

fn status_failure<Source>(status: u16, source: Source) -> HealthProbeError
where
    Source: Error + Send + Sync + 'static,
{
    let message = source.to_string();
    let mut facts = extract_facts(message.as_bytes(), Some(status));
    facts.response = ResponseFacts::base_llm_exception(Some(status));
    let class = status_error_class(&facts, &message, "", None, None)
        .unwrap_or_else(|| plain_error(&message));
    HealthProbeError::Backend {
        class,
        message,
        source: Box::new(source),
    }
}

pub(crate) fn reply(hidden: Option<&Json>) -> HealthProbeReply {
    HealthProbeReply {
        hidden_headers: provider_response_headers(hidden)
            .unwrap_or_default()
            .into_iter()
            .collect(),
    }
}

fn json_reply(body: &Json) -> HealthProbeReply {
    if let Json::Object(fields) = body {
        reply(fields.get("_hidden_params"))
    } else {
        HealthProbeReply::default()
    }
}

fn entry(
    server: &Arc<ServerState>,
    credentials: Option<ocr::Credentials>,
) -> Result<Arc<HealthCheckEntry>, BuildError> {
    let catalog = Arc::clone(&server.shared.model_cost.load().catalog);
    let backend = backend(server, &catalog, credentials)?;
    Ok(Arc::new(build_health_check_entry(HealthEntryDeps {
        backend,
        resolver: Arc::new(Resolver::from(server.as_ref())),
        catalog,
        redactor: Arc::clone(&server.redactor),
        redact_secrets: true,
        clock: || Utc::now().fixed_offset(),
        next_id: || Uuid::new_v4().to_string(),
    })))
}

fn backend(
    server: &Arc<ServerState>,
    catalog: &Arc<ModelCatalog>,
    credentials: Option<ocr::Credentials>,
) -> Result<NativeHealthBackend, BuildError> {
    let mut models = ProviderModelSets::default();
    models.add_known_models(catalog);
    let completion = router_completion(server)?;
    let prices = server.cost_service.service.as_ref().map_err(|error| {
        tracing::warn!(%error, "health probe pricing unavailable");
        BuildError::Prices
    })?;
    let direct = Arc::new(DirectProbes::new(server)?);
    let probes = Arc::new(sdk::SdkProbes(Arc::downgrade(server)));
    Ok(NativeHealthBackend {
        chat: Arc::new(ChatProbe(Arc::clone(
            &completion.completion.parts.async_target,
        ))),
        completion: Arc::<DirectProbes>::clone(&direct),
        embedding: direct,
        audio_speech: Arc::<sdk::SdkProbes>::clone(&probes),
        audio_transcription: Arc::<sdk::SdkProbes>::clone(&probes),
        image_generation: Arc::<sdk::SdkProbes>::clone(&probes),
        image_edit: Arc::<sdk::SdkProbes>::clone(&probes),
        batch: Arc::<sdk::SdkProbes>::clone(&probes),
        rerank: Arc::<sdk::SdkProbes>::clone(&probes),
        responses: Arc::<sdk::SdkProbes>::clone(&probes),
        evaluation: Arc::<sdk::SdkProbes>::clone(&probes),
        video_generation: probes,
        ocr: Arc::new(ocr::OcrProbe {
            server: Arc::downgrade(server),
            credentials,
        }),
        realtime_probe: Arc::new(realtime::build(server, catalog)?),
        prices: Arc::new(ServicePrices(Arc::clone(prices))),
        model_sets: Arc::new(models),
    })
}

struct Resolver(CatalogTables);

impl From<&ServerState> for Resolver {
    fn from(server: &ServerState) -> Self {
        let shared = &server.shared;
        let mut tables = CatalogTables::new(Arc::clone(&shared.model_cost));
        tables.environment.clone_from(&shared.environment);
        let models = &server.auth_context_sources.models;
        tables
            .known_model_names
            .extend(models.iter().map(|row| row.model_name.clone()));
        Self(tables)
    }
}

impl ProviderResolver for Resolver {
    fn resolve(&self, request: &ResolutionRequest<'_>) -> Result<ResolvedModel, ResolutionError> {
        let snapshot = self.0.model_cost.load();
        resolve(request, &self.0.context(&snapshot))
    }
}

pub(super) struct Provider {
    identity_field: String,
    server: Weak<ServerState>,
    default: Arc<Result<Arc<HealthCheckEntry>, BuildError>>,
    snapshot: Option<CycleCatalog>,
}

pub(super) fn probes(server: &Arc<ServerState>) -> (Arc<Provider>, LiveHealth) {
    server
        .health
        .probes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(|| build_probes(server))
        .clone()
}

fn build_probes(server: &Arc<ServerState>) -> (Arc<Provider>, LiveHealth) {
    let provider = Arc::new(Provider {
        identity_field: (server.executor.next_id)().to_string(),
        server: Arc::downgrade(server),
        default: Arc::new(entry(server, None)),
        snapshot: None,
    });
    let base = Arc::clone(&provider);
    let live = LiveHealth {
        next_id: server.executor.next_id,
        router: Arc::clone(&server.shared.router),
        identity_field: provider.identity_field.clone(),
        bind: Arc::new(move |identity_field, catalog| -> Arc<dyn ProviderHealth> {
            Arc::new(Provider {
                identity_field,
                server: Weak::clone(&base.server),
                default: Arc::clone(&base.default),
                snapshot: Some(catalog),
            })
        }),
    };
    (provider, live)
}

impl Provider {
    pub(super) fn select(
        &self,
        params: &mut JsonObject,
        mode: Option<&str>,
    ) -> Result<Arc<HealthCheckEntry>, ProbeFailure> {
        // Strip the identity before logging, resolution or dispatch, even for non-OCR modes.
        let identity = params.shift_remove(&self.identity_field);
        if matches!(mode, Some("ocr") | None)
            && let Some(Json::Text(id)) = identity
            && let Some(server) = self.server.upgrade()
            && let Some(credentials) =
                ocr::credentials(&server, self.snapshot.as_ref(), &id, params)?
        {
            return entry(&server, Some(credentials))
                .map_err(|error| ProbeFailure::internal(error.to_string()));
        }
        self.default
            .as_ref()
            .as_ref()
            .map(Arc::clone)
            .map_err(|error| ProbeFailure::internal(error.to_string()))
    }
}

#[async_trait]
impl ProviderHealth for Provider {
    async fn check(&self, mut request: ProbeRequest) -> Result<ProbeResponse, ProbeFailure> {
        let entry = self.select(&mut request.params, request.mode.as_deref())?;
        let fields = transcode(&request.params)
            .map_err(|error| ProbeFailure::internal(error.to_string()))?;
        let params = HealthProbeParams::from_map(fields)
            .map_err(|error| ProbeFailure::internal(error.to_string()))?;
        let outcome = Box::pin(entry.check_health(
            params,
            request.mode,
            Some(request.prompt),
            Some(request.input),
        ))
        .await;
        match outcome {
            HealthCheckOutcome::Healthy(reply) => Ok(ProbeResponse {
                remaining_requests: reply.remaining_requests,
                remaining_tokens: reply.remaining_tokens,
                region: reply.region,
            }),
            HealthCheckOutcome::Failed(failure) => Err(failed(*failure)),
        }
    }
}

fn failed(failure: HealthCheckFailure) -> ProbeFailure {
    let status_code = if let HealthEntryError::Probe {
        source: HealthProbeError::Backend { class, .. },
    } = &failure.exception
    {
        class_status(class).unwrap_or(500)
    } else {
        500
    };
    ProbeFailure {
        message: failure.error,
        status_code,
        raw_request_typed_dict: failure
            .raw_request
            .as_ref()
            .and_then(|raw| transcode(raw).ok()),
    }
}
