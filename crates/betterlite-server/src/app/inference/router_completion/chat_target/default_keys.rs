use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;

use super::super::identity::r#override;
use super::{ChatTarget, CompletionError, EntrySections, Leg, RowError, row_error};

mod tests;

pub(super) type ManagedContext<'call> = ResolutionContext<'call, dyn EnvironmentLookup + 'call>;

type Reads = BTreeMap<String, Option<SecretString>>;
type Prepared = Result<ChatDeployment, CallError>;

// the reads awaited before this pass, and the first name the pass asked for without one, as LiteLLM's or-chains read lazily
struct ManagedEnvironment<'call> {
    reads: &'call Reads,
    missed: Cell<Option<String>>,
}

impl EnvironmentLookup for ManagedEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.secret(name)
            .map(|value| value.expose_secret().to_owned())
    }

    fn secret(&self, name: &str) -> Option<SecretString> {
        if let Some(read) = self.reads.get(name) {
            return read.clone();
        }
        let first = self.missed.take();
        self.missed.set(first.or_else(|| Some(name.to_owned())));
        None
    }
}

async fn read_default(
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Option<SecretString> {
    match secrets.get_secret_str(environment, name, None).await {
        Ok(value) => value.filter(|secret| !secret.expose_secret().is_empty()),
        Err(_error) => {
            tracing::warn!(name, "could not read provider default");
            None
        }
    }
}

// runs on the blocking pool and the resolution is sync, so each pass blocks on the one name it missed first until a pass misses none
pub(super) fn prepare(
    mut target: ChatTarget,
    mut request: RequestMap,
) -> Result<(ChatTarget, RequestMap), CallError> {
    if let Some(Json::Text(org)) = request.get("organization") {
        Arc::make_mut(&mut target.rows).defaults.organization = Some(org.clone());
    }
    // ChatCalls carries the same live lookup as Shared.secrets, including manager replacements.
    let secrets = Arc::clone(&target.client.calls.anthropic.secrets.lookup);
    let runtime = Handle::current();
    let mut reads = Reads::new();
    loop {
        let untouched = request.clone();
        let (prepared, missed) = resolve_pass(&target, &mut request, &reads);
        let Some(name) = missed else {
            Arc::make_mut(&mut target.rows).prepared = Some(prepared?);
            return Ok((target, request));
        };
        request = untouched;
        let read = runtime.block_on(read_default(&secrets, &target.rows.environment, &name));
        reads.insert(name, read);
    }
}

fn resolve_pass(
    target: &ChatTarget,
    request: &mut RequestMap,
    reads: &Reads,
) -> (Result<Prepared, CallError>, Option<String>) {
    let managed = ManagedEnvironment {
        reads,
        missed: Cell::default(),
    };
    let lookup: &dyn EnvironmentLookup = &managed;
    let snapshot = target.rows.model_cost.load();
    let names = BTreeSet::new();
    let context = target.rows.context(&snapshot, &names, lookup);
    let prepared = target.pick_with(request, Some(&context));
    // The async SDK infers the original provider before applying an Azure override.
    let bridged = if let Ok(picked) = &prepared
        && !azure_override(request)
        && !picked.api_base.is_empty()
        && let slug @ ("openai" | "azure" | "azure_ai") = Provider::slug(picked)
    {
        bridge_arguments(target, request, picked, slug, &context)
    } else {
        Ok(())
    };
    (bridged.map(|()| prepared), managed.missed.take())
}

fn bridge_arguments(
    target: &ChatTarget,
    request: &mut RequestMap,
    picked: &ChatDeployment,
    slug: &str,
    context: &ManagedContext<'_>,
) -> Result<(), CallError> {
    let explicit = text(request, "custom_llm_provider").filter(|name| !name.is_empty());
    let azure_ai = explicit.map_or_else(
        || picked.litellm_model.starts_with("azure_ai/"),
        |provider| provider == "azure_ai",
    );
    if explicit.is_none() && matches!(target.leg, Leg::Async) {
        resolve_original(target, request, picked, context, azure_ai)?;
    }
    if explicit != Some(slug) {
        let provider = Json::Text(slug.to_owned());
        request.insert("custom_llm_provider".to_owned(), provider);
    }
    // The SDK classifies a literal azure/ prefix before applying an explicit provider.
    if azure_ai
        && slug == "azure"
        && let DeploymentProvider::Unsupported { model } = &picked.provider
        && let Some(Json::Text(name)) = request.get_mut("model")
    {
        name.clone_from(model);
    }
    if matches!(request.get("api_base"), None | Some(Json::Null)) {
        request.insert("api_base".to_owned(), Json::Text(picked.api_base.clone()));
    }
    Ok(())
}

// The async SDK resolves the caller's original model before the provider is overridden.
fn resolve_original(
    target: &ChatTarget,
    request: &RequestMap,
    picked: &ChatDeployment,
    context: &ManagedContext<'_>,
    azure_ai: bool,
) -> Result<(), CallError> {
    let original = ResolutionRequest {
        model: text(request, "model").unwrap_or_default(),
        custom_llm_provider: None,
        api_base: text(request, "api_base")
            .filter(|base| !base.is_empty())
            .or_else(|| text(request, "base_url")),
        api_key: picked.api_key.as_ref(),
    };
    // The same qualified Azure AI model already resolved its managed defaults in this context.
    let same = azure_ai && original.model == picked.litellm_model;
    if !same || original.api_base.is_some() {
        resolve(&original, context).map_err(|error| {
            target
                .client
                .deployment_error(original.model, CompletionError::Resolve(error))
        })?;
    }
    Ok(())
}

// Only the original row distinguishes configured credentials from the environment defaults filled at startup.
pub(super) fn startup_attempt(
    target: &ChatTarget,
    found: &ChatDeployment,
    request: &RequestMap,
    original: Option<&(ModelDeployment, EntrySections)>,
    context: Option<&ManagedContext<'_>>,
) -> Result<ChatDeployment, CallError> {
    let mut picked = r#override::for_attempt(found, request)?;
    let (Some(inputs), Some(resolution)) = (original, context) else {
        return Ok(picked);
    };
    let (mut row, mut sections) = inputs.clone();
    let provider = if azure_override(request) {
        Some("azure")
    } else {
        text(request, "custom_llm_provider")
    };
    if let Some(name) = provider {
        name.clone_into(sections.custom_llm_provider.get_or_insert_default());
    }
    if let Some(Json::Bool(given)) = request.get("use_xai_oauth") {
        sections.use_xai_oauth = *given;
    }
    row.litellm_params.model = Some(picked.litellm_model.clone());
    if let Some(Json::Text(_)) = request.get("api_key") {
        row.litellm_params.api_key = picked.api_key.take();
    }
    let fresh = target
        .rows
        .resolve_sections(&row, sections, resolution)
        .map_err(|error| row_error(&target.client, &row.model_name, error, true))?;
    picked.provider = fresh.provider;
    picked.use_xai_oauth = fresh.use_xai_oauth;
    picked.api_key = fresh.api_key;
    picked.organization = fresh.organization;
    // The validated base has already lost its query and userinfo. Keep both with their new endpoint.
    picked.api_base = fresh.api_base;
    picked.endpoint = fresh.endpoint;
    picked.authorization = fresh.authorization;
    Ok(picked)
}

fn azure_override(request: &RequestMap) -> bool {
    matches!(request.get("azure"), Some(Json::Bool(true)))
        || text(request, "deployment_id").is_some()
}

pub(super) fn resolve_row(
    target: &ChatTarget,
    row: &ModelDeployment,
    params: &RequestMap,
    context: Option<&ManagedContext<'_>>,
) -> Result<ChatDeployment, RowError> {
    let rows = &target.rows;
    context.map_or_else(
        || rows.resolve(row, params),
        |resolution| {
            let sections = EntrySections::of_row(params, &rows.environment)?;
            rows.resolve_sections(row, sections, resolution)
        },
    )
}
