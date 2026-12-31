use std::collections::BTreeMap;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::ExposeSecret as _;

use super::{
    CredentialError, PassThroughDeployment, ProviderResolver, VertexPassThroughCredentials,
    credential_values, json_text,
};

pub(super) fn resolved_vertex_deployments<'deployment>(
    deployments: &'deployment [PassThroughDeployment],
    resolve_provider: &ProviderResolver,
    credentials: &CredentialSnapshot,
) -> Vec<(
    &'deployment PassThroughDeployment,
    VertexPassThroughCredentials,
)> {
    deployments
        .iter()
        .filter_map(|deployment| {
            let record = vertex_deployment(resolve_provider, credentials, deployment)?;
            Some((deployment, record))
        })
        .collect()
}

fn vertex_deployment(
    resolve_provider: &ProviderResolver,
    credentials: &CredentialSnapshot,
    deployment: &PassThroughDeployment,
) -> Option<VertexPassThroughCredentials> {
    let params = &deployment.litellm_params;
    if !params.use_in_pass_through {
        return None;
    }
    let model = params.model.as_deref()?;
    if resolve_provider(model, params.custom_llm_provider.as_deref()).as_deref()
        != Some("vertex_ai")
    {
        return None;
    }
    let values = credential_values(credentials, params);
    let vertex_project =
        json_text(values.get("vertex_project")).or(params.vertex_project.as_deref())?;
    let vertex_location =
        json_text(values.get("vertex_location")).or(params.vertex_location.as_deref())?;
    let stored = values
        .get("vertex_credentials")
        .filter(|value| matches!(value, Json::Text(_) | Json::Object(_)));
    let vertex_credentials = stored
        .or_else(|| {
            params
                .vertex_credentials
                .as_ref()
                .filter(|value| matches!(value, Json::Text(_) | Json::Object(_)))
        })
        .cloned();
    Some(VertexPassThroughCredentials {
        vertex_project: Some(vertex_project.to_owned()),
        vertex_location: Some(vertex_location.to_owned()),
        vertex_credentials,
    })
}

pub async fn vertex_config_from(
    config: Option<JsonObject>,
    environment: &BTreeMap<String, String>,
    lookup: &SecretLookup,
) -> Result<VertexPassThroughCredentials, CredentialError> {
    let Some(mut document) = config else {
        return vertex_defaults(lookup, environment).await;
    };
    for (field, value) in &mut document {
        let valid = match field.as_str() {
            "vertex_project" | "vertex_location" => matches!(value, Json::Text(_) | Json::Null),
            "vertex_credentials" => matches!(value, Json::Text(_) | Json::Object(_) | Json::Null),
            _ => false,
        };
        if !valid {
            return Err(CredentialError::InvalidConfig {
                field: field.clone(),
            });
        }
        let Json::Text(reference) = value else {
            continue;
        };
        if !reference.starts_with("os.environ/") {
            continue;
        }
        *value = nonempty_secret(lookup, environment, reference)
            .await?
            .map_or(Json::Null, Json::Text);
    }
    Ok(VertexPassThroughCredentials {
        vertex_project: json_text(document.get("vertex_project")).map(str::to_owned),
        vertex_location: json_text(document.get("vertex_location")).map(str::to_owned),
        vertex_credentials: match document.get("vertex_credentials") {
            Some(value @ (Json::Text(_) | Json::Object(_))) => Some(value.clone()),
            _ => None,
        },
    })
}

async fn vertex_defaults(
    lookup: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<VertexPassThroughCredentials, CredentialError> {
    Ok(VertexPassThroughCredentials {
        vertex_project: nonempty_secret(lookup, environment, "DEFAULT_VERTEXAI_PROJECT").await?,
        vertex_location: nonempty_secret(lookup, environment, "DEFAULT_VERTEXAI_LOCATION").await?,
        vertex_credentials: nonempty_secret(
            lookup,
            environment,
            "DEFAULT_GOOGLE_APPLICATION_CREDENTIALS",
        )
        .await?
        .map(Json::Text),
    })
}

async fn nonempty_secret(
    lookup: &SecretLookup,
    environment: &BTreeMap<String, String>,
    name: &str,
) -> Result<Option<String>, CredentialError> {
    let secret = lookup.get_secret_str(environment, name, None).await?;
    Ok(secret
        .filter(|text| !text.expose_secret().is_empty())
        .map(|text| text.expose_secret().to_owned()))
}
