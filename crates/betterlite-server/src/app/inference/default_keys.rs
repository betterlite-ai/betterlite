pub(crate) mod managed_environment;
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::openai_chain::OPENAI_ORGANIZATION;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::text_completion_execution::CompletionExecutor;
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use tokio::runtime::Handle;
use tokio::task::JoinSet;

use self::managed_environment::{ManagedEnvironment, Withheld, read_default};
use crate::app::inference::completion_target::CompletionError;
use crate::app::inference::router_completion::chat_target::attempt_row::azure_override;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};

pub(crate) type AttemptContext<'call> = ResolutionContext<'call, dyn EnvironmentLookup + 'call>;

type Prepared = Result<ChatDeployment, CallError>;
type Resolved = (ChatTarget, RequestMap, bool);

// the LiteLLM entry whose branch reads the attempt's defaults: completion()'s chat chain, embedding(), text_completion(), responses() or the audio calls
pub(crate) enum AttemptCall<'call> {
    Completion,
    Embedding,
    // transcription() and speech(), whose get_llm_provider reads no OPENAI name
    Audio,
    TextCompletion {
        execution: &'call CompletionExecutor,
    },
    Responses,
}

// the attempt's deployment, resolved per call over the live manager and map, with the chat bridge's arguments
pub(crate) async fn attempt_deployment(
    target: &ChatTarget,
    request: RequestMap,
    call: AttemptCall<'_>,
) -> Result<(ChatTarget, RequestMap), CallError> {
    let mut picker = target.clone();
    // embedding() reads litellm.organization and then OPENAI_ORGANIZATION, never the call's own
    let (own_organization, withheld, bridged, deferred) = match call {
        AttemptCall::Completion => (true, None, true, None),
        AttemptCall::Embedding => (false, None, false, None),
        AttemptCall::Audio => {
            // The audio transport reads litellm.api_base itself, so only the row's own base counts as declared.
            Arc::make_mut(&mut picker.rows).defaults.api_bases.clear();
            (false, Some(Withheld::Audio), false, None)
        }
        AttemptCall::TextCompletion { execution } => {
            (true, Some(Withheld::Organization), false, Some(execution))
        }
        // responses() takes no organization and no Responses config reads OPENAI_ORGANIZATION
        AttemptCall::Responses => (false, Some(Withheld::Organization), false, None),
    };
    if own_organization && let Some(Json::Text(org)) = request.get("organization") {
        Arc::make_mut(&mut picker.rows).defaults.organization = Some(org.clone());
    }
    let secrets = &target.client.calls.anthropic.secrets;
    let environment = ManagedEnvironment {
        secrets: secrets.clone(),
        runtime: Handle::current(),
        withheld,
        asked: AtomicBool::new(false),
    };
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || resolve_attempt(picker, request, environment, bridged));
    let Some(Ok(resolved)) = jobs.join_next().await else {
        let error = plain_error("could not resolve chat deployment");
        return Err(CallError::from(error));
    };
    let (mut ready, arguments, asked) = resolved?;
    if let Some(execution) = deferred
        && asked
    {
        read_deferred_organization(&mut ready, execution, secrets).await;
    }
    Ok((ready, arguments))
}

// _complete_text_completion_openai never reads OPENAI_ORGANIZATION, and the chat chain a chat model runs does
async fn read_deferred_organization(
    ready: &mut ChatTarget,
    execution: &CompletionExecutor,
    secrets: &LiveSecrets,
) {
    if let Some(Ok(deployment)) = &mut Arc::make_mut(&mut ready.rows).prepared
        && execution.endpoint(deployment) == CompletionEndpoint::Chat
    {
        let organization = read_default(secrets, OPENAI_ORGANIZATION).await;
        deployment.organization = organization.map(|value| value.expose_secret().to_owned());
    }
}

fn resolve_attempt(
    mut target: ChatTarget,
    mut request: RequestMap,
    environment: ManagedEnvironment,
    bridged: bool,
) -> Result<Resolved, CallError> {
    let prepared = resolve_pass(&target, &mut request, &environment, bridged)?;
    Arc::make_mut(&mut target.rows).prepared = Some(prepared);
    Ok((target, request, environment.asked.into_inner()))
}

fn resolve_pass(
    target: &ChatTarget,
    request: &mut RequestMap,
    environment: &ManagedEnvironment,
    bridged: bool,
) -> Result<Prepared, CallError> {
    let lookup: &dyn EnvironmentLookup = environment;
    let snapshot = target.rows.model_cost.load();
    let names = BTreeSet::new();
    let context = target.rows.context(&snapshot, &names, lookup);
    let prepared = target.pick_with(request, Some(&context));
    // The async SDK infers the original provider before applying an Azure override.
    if bridged
        && let Ok(picked) = &prepared
        && !azure_override(request)
        && !picked.api_base.is_empty()
        && let slug @ ("openai" | "azure" | "azure_ai") = Provider::slug(picked)
    {
        bridge_arguments(target, request, picked, slug, &context)?;
    }
    Ok(prepared)
}

fn bridge_arguments(
    target: &ChatTarget,
    request: &mut RequestMap,
    picked: &ChatDeployment,
    slug: &str,
    context: &AttemptContext<'_>,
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
    context: &AttemptContext<'_>,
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
