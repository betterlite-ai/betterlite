use super::error::BindingError;
use super::wire::sensitive_headers;
use crate::gdc_auth::headers::{set_bearer_token, set_content_type, set_quota_project};
use crate::gdc_auth::key::{GdcKey, decode_gdc_key};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_config::sections::compatible_provider_settings::Settings;
use betterlite_config::sections::gdc_settings::CallSettings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::gdc_policy;
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::{Json, Object};
use http::HeaderMap;
use secrecy::{ExposeSecret as _, SecretString};

pub(super) fn bearer_headers(
    deployment: &Deployment,
    supplied: Headers,
    optional: &Object,
) -> Result<HeaderMap, BindingError> {
    let project = project(deployment, optional)?;
    let identifier = gdc_policy::validate_path_id(&project, "vertex_project", &deployment.model)?;
    let key = deployment
        .api_key
        .as_ref()
        .ok_or(OperationError::MissingApiKey)?;
    let decoded = decode_gdc_key(key.expose_secret().as_bytes(), &deployment.model)?;
    let GdcKey::Bearer(token) = decoded else {
        return Err(BindingError::Operation(
            OperationError::UnsupportedOperation {
                provider: ProviderId::Gdc.to_string(),
                operation: String::from(
                    "service-account exchange requires the injected GDC authenticator",
                ),
            },
        ));
    };
    let mut headers = supplied
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect();
    set_bearer_token(&mut headers, &token);
    set_content_type(&mut headers);
    set_quota_project(&mut headers, identifier);
    let plain = headers
        .into_iter()
        .map(|(name, value)| (name, value.expose_secret().to_owned()))
        .collect();
    sensitive_headers(&plain)
}

fn project(deployment: &Deployment, optional: &Object) -> Result<Json, BindingError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible);
    let empty = CallSettings::default();
    let call = deployment
        .regional
        .as_deref()
        .and_then(|runtime| runtime.compatible.gdc_models.get(&deployment.model))
        .unwrap_or(&empty);
    let project =
        gdc_policy::effective_project(&deployment.api_base, call, &settings.gdc.global, optional)
            .ok_or_else(|| gdc_policy::GdcPolicyError::Missing {
            what: "project",
            model: deployment.model.clone(),
        })?;
    Ok(project)
}
