use super::params::DEFAULT_PROVIDER;
use super::request::{InteractionCreateRequest, InteractionEndpoint};
use betterlite_http::interactions::base::ClientError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, resolve,
};
use indexmap::IndexMap;
pub(crate) struct Routed {
    pub(crate) model: Option<String>,
    pub(crate) provider: String,
}
pub(crate) fn requested_provider(
    named: Option<&str>,
    kwargs: &IndexMap<String, Json>,
) -> Result<Option<String>, ClientError> {
    if let Some(provider) = named {
        return Ok(Some(provider.to_owned()));
    }
    optional_text(kwargs, "custom_llm_provider")
}
pub(crate) fn pre_resolve_provider(
    request: &InteractionCreateRequest<'_>,
    requested: Option<&str>,
    endpoint: &InteractionEndpoint,
    resolution: &ResolutionContext<'_>,
) -> Result<Option<String>, ResolutionError> {
    if requested.is_some() {
        return Ok(requested.map(str::to_owned));
    }
    let Some(model) = request.model else {
        return Ok(Some(DEFAULT_PROVIDER.to_owned()));
    };
    let resolved = resolve(
        &ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: endpoint.api_base.as_deref(),
            api_key: endpoint.api_key.as_ref(),
        },
        resolution,
    )?;
    Ok(Some(resolved.provider.slug().to_owned()))
}
pub(crate) fn route(
    request: &InteractionCreateRequest<'_>,
    requested: Option<&str>,
    endpoint: &InteractionEndpoint,
    resolution: &ResolutionContext<'_>,
) -> Result<Routed, ResolutionError> {
    let named = requested
        .filter(|provider| !provider.is_empty())
        .map(str::to_owned);
    let mut model = request.model.map(str::to_owned);
    if request.agent.is_some() && model.as_deref() == request.agent {
        model = None;
    }
    let Some(name) = model else {
        return Ok(Routed {
            model: None,
            provider: named.unwrap_or_else(|| DEFAULT_PROVIDER.to_owned()),
        });
    };
    let resolved = resolve(
        &ResolutionRequest {
            model: &name,
            custom_llm_provider: named.as_deref(),
            api_base: endpoint.api_base.as_deref(),
            api_key: endpoint.api_key.as_ref(),
        },
        resolution,
    )?;
    Ok(Routed {
        model: Some(resolved.model),
        provider: resolved.provider.slug().to_owned(),
    })
}
fn optional_text(
    kwargs: &IndexMap<String, Json>,
    field: &'static str,
) -> Result<Option<String>, ClientError> {
    match kwargs.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(ClientError::FieldType {
                field,
                expected: "a string",
            })
        }
    }
}
