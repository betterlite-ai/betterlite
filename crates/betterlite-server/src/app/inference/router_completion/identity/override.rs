use betterlite_config::types::LiteLlmParams;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_router::deployment_affinity::json::request_model_info;
use betterlite_router::model_catalog_lookup::fields::text;

use crate::app::inference::router_completion::chat_target::ChatTarget;

// completion() turns the azure flag and a deployment_id into an Azure call before get_llm_provider reads the caller's provider.
fn asked_provider(kw: &JsonObject) -> Option<&str> {
    if matches!(kw.get("azure"), Some(Json::Bool(true))) || text(kw, "deployment_id").is_some() {
        return Some("azure");
    }
    text(kw, "custom_llm_provider")
}

// _update_kwargs_with_deployment merged the startup row's own custom_llm_provider, so only another one resolves a wildcard again.
pub(in crate::app::inference::router_completion) fn overrides(
    row: &ChatDeployment,
    kw: &JsonObject,
) -> bool {
    let team = request_model_info(kw).and_then(|info| text(info, "team_public_model_name"));
    let names = [row.model_group.as_str(), row.litellm_model.as_str()];
    let wildcard = names.iter().chain(&team).any(|name| name.contains('*'));
    // Only an OpenAI row gets the OpenAI adapter, and prefix_provider put any other configured provider ahead of the model.
    let own = match &row.provider {
        Provider::OpenAi { .. } => Some("openai"),
        Provider::Unsupported { model } => model
            .strip_suffix(row.litellm_model.as_str())
            .and_then(|prefix| prefix.strip_suffix('/')),
    };
    wildcard && asked_provider(kw).is_some_and(|provider| Some(provider) != own)
}

impl ChatTarget {
    // get_llm_provider can rename the provider and strip a model prefix (cohere/x to x); a startup wildcard hands over only its provider.
    pub(in crate::app::inference::router_completion) fn resolution_kwargs(
        &self,
        kw: &JsonObject,
        params: &mut LiteLlmParams,
        startup: Option<&ChatDeployment>,
    ) -> Option<JsonObject> {
        let provider = asked_provider(kw)?;
        let deployment = text(kw, "deployment_id");
        let typed = params.model.as_deref();
        let model = deployment.or(typed).unwrap_or_default().to_owned();
        let asked = ResolutionRequest {
            model: &model,
            custom_llm_provider: Some(provider),
            api_base: None,
            api_key: None,
        };
        let outcome = self.rows.with_context(|context| resolve(&asked, context));
        let resolved = outcome.ok();
        let found = resolved.as_ref();
        let slug = found.map_or(provider, |known| known.provider.slug());
        let qualified = found.is_some_and(|known| model == format!("{slug}/{}", known.model));
        if let Some(known) = found
            && !qualified
        {
            params.model = Some(known.model.clone());
        } else if deployment.is_some() {
            params.model = Some(model);
        }
        let mut kwargs = match startup {
            Some(_) => JsonObject::new(),
            None if text(kw, "custom_llm_provider") == Some(slug) => return None,
            None => kw.clone(),
        };
        let chosen = Json::Text(slug.to_owned());
        kwargs.insert("custom_llm_provider".to_owned(), chosen);
        if startup.is_some_and(|row| row.use_xai_oauth) {
            kwargs.insert("use_xai_oauth".to_owned(), Json::Bool(true));
        }
        Some(kwargs)
    }
}
