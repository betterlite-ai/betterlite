use betterlite_config::sections::codestral_credentials::Settings;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::codestral_call::error::CodestralCallError;
use betterlite_openai::codestral_call::execute::CodestralCall;
use betterlite_openai::codestral_call::log::CallLogger;
use betterlite_openai::codestral_call::plan::{CodestralRequest, prepare};
use betterlite_openai::codestral_call::stream::ChunkStream;
use betterlite_openai::codestral_records::RecordSource;
use betterlite_openai::codestral_records::reply::CodestralReply;
use betterlite_openai::mistral_options::ReasoningEffortSelector;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::reasoning_effort_capability::declared::{
    declared_efforts_for_model, effort_from_wire, effort_wire_name,
};
use betterlite_openai::reasoning_effort_capability::nearest_declared_effort;
use betterlite_prompts::factory::PromptFactory;
use chrono::Utc;
use secrecy::SecretString;
use uuid::Uuid;
mod tests;

pub struct Efforts<'catalog>(pub Option<&'catalog ModelCostMap>);

impl ReasoningEffortSelector for Efforts<'_> {
    fn accepted_effort(&self, model: &str, requested: &str) -> Option<String> {
        let declared = declared_efforts_for_model(model, "mistral", self.0?)?;
        let level = nearest_declared_effort(effort_from_wire(requested)?, &declared);
        Some(effort_wire_name(level).to_owned())
    }
}

pub fn fim_target(
    explicit: Option<&str>,
    key: Option<&SecretString>,
    options: &mut Object,
    settings: &Settings,
) -> (String, Option<SecretString>) {
    let mut take = |name: &str| options.remove(name)?.as_str().map(str::to_owned);
    let url = explicit
        .map(str::to_owned)
        .or_else(|| take("api_base"))
        .or_else(|| take("base_url"))
        .or_else(|| settings.global_base.clone())
        .unwrap_or_else(|| "https://codestral.mistral.ai/v1/fim/completions".to_owned());
    (url, key.or(settings.fim_key.as_ref()).cloned())
}

pub enum Completion {
    Reply(Box<CodestralReply>),
    Stream(ChunkStream),
}

pub async fn fim(
    call: &CodestralCall,
    request: &CodestralRequest<'_>,
    prompts: &PromptFactory,
    settings: &Settings,
    mut log: Box<dyn CallLogger + Send>,
) -> Result<Completion, CodestralCallError> {
    let mut params = request.optional_params.clone();
    let (url, key) = fim_target(request.api_base, request.api_key, &mut params, settings);
    let resolved = CodestralRequest {
        api_base: Some(&url),
        api_key: key.as_ref(),
        optional_params: &params,
        ..*request
    };
    let now = Utc::now();
    let plan = prepare(&resolved, prompts, now, &mut *log).await?;
    let source = RecordSource {
        id: Uuid::new_v4(),
        created: now.timestamp(),
    };
    if plan.wrapper.is_some() {
        return call.stream(plan, source, log).map(Completion::Stream);
    }
    let reply = call.complete(&plan, source, &mut *log).await?;
    Ok(Completion::Reply(Box::new(reply)))
}
