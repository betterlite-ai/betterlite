use std::convert::Infallible;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::error::{Refusal, UploadPolicyError};
use crate::api::model_credentials::CredentialSource;

// Router.get_model_list(model_name, team_id): the model_info of each deployment the name reaches, none for no list
pub trait DeploymentModels: CredentialSource {
    fn model_list(
        &self,
        model_name: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<JsonObject>, Self::Error>;
}

// _validate_passthrough_upload's keyword arguments
pub struct PassthroughUpload<'request> {
    pub purpose: &'request str,
    pub target_model_names: &'request [String],
    pub model: Option<&'request str>,
    pub target_storage: Option<&'request str>,
    pub team_id: Option<&'request str>,
}

type PassthroughError<Router> = UploadPolicyError<<Router as CredentialSource>::Error, Infallible>;

// _validate_passthrough_upload: purpose, then storage, then every named deployment in order
pub fn validate_passthrough_upload<Router>(
    upload: &PassthroughUpload<'_>,
    router: Option<&Router>,
) -> Result<(), PassthroughError<Router>>
where
    Router: DeploymentModels,
{
    let named = named_deployments(upload).map_err(UploadPolicyError::from)?;
    for (param, name) in named {
        // without a router no name resolves to anything
        let vertex = match router {
            Some(models) => vertex_only(models, name, upload.team_id)?,
            None => false,
        };
        if !vertex {
            let message = format!(
                "`passthrough` is only supported for Vertex AI deployments; '{name}' does not resolve to vertex_ai deployments only."
            );
            return Err(UploadPolicyError::from(Refusal(message, param)));
        }
    }
    Ok(())
}

// the checks that need no router, and the deployments the upload names with the argument that named each
fn named_deployments<'request>(
    upload: &PassthroughUpload<'request>,
) -> Result<Vec<(&'static str, &'request str)>, Refusal> {
    let purpose = upload.purpose;
    if purpose != "batch" {
        let message = format!(
            "`passthrough` uploads the file bytes unchanged for a native Vertex batch, so purpose must be 'batch', got '{purpose}'."
        );
        return Err(Refusal(message, "passthrough"));
    }
    let explicit = upload
        .target_storage
        .filter(|storage| !storage.is_empty() && *storage != "default");
    if let Some(storage) = explicit {
        let message = format!(
            "`passthrough` writes the native batch file to the Vertex AI deployment's GCS bucket, so it cannot be combined with target_storage='{storage}'."
        );
        return Err(Refusal(message, "target_storage"));
    }
    let targets = upload
        .target_model_names
        .iter()
        .map(|name| ("target_model_names", name.as_str()));
    let model = upload
        .model
        .filter(|model| !model.is_empty())
        .map(|model| ("model", model));
    let named: Vec<(&'static str, &str)> = targets.chain(model).collect();
    if named.is_empty() {
        let message = "`passthrough` needs the Vertex AI deployment that will run the batch, since native rows carry no model: pass `target_model_names` or `model`.";
        return Err(Refusal(message.to_owned(), "target_model_names"));
    }
    Ok(named)
}

// _resolves_to_vertex_deployments_only: the name and every deployment with a model_info.id are vertex_ai
fn vertex_only<Router>(
    router: &Router,
    name: &str,
    team_id: Option<&str>,
) -> Result<bool, PassthroughError<Router>>
where
    Router: DeploymentModels,
{
    // _deployment_provider(...) == "vertex_ai"
    let is_vertex = |model_id: &str| -> Result<bool, PassthroughError<Router>> {
        let credentials = router.credentials_with_provider(model_id, team_id);
        let found = credentials.map_err(|source| UploadPolicyError::Source {
            model: model_id.to_owned(),
            source,
        })?;
        Ok(found.is_some_and(|values| matches!(values.get("custom_llm_provider"), Some(Json::Text(provider)) if provider == "vertex_ai")))
    };
    if !is_vertex(name)? {
        return Ok(false);
    }
    let rows = router
        .model_list(name, team_id)
        .map_err(|source| UploadPolicyError::Source {
            model: name.to_owned(),
            source,
        })?;
    for info in rows {
        // str() of the id; a list or object id names no deployment
        let id = match info.get("id") {
            None => continue,
            Some(Json::Text(id)) => id.clone(),
            Some(Json::Number(number)) => number.to_string(),
            Some(Json::Bool(true)) => "True".to_owned(),
            Some(Json::Bool(false)) => "False".to_owned(),
            Some(Json::Null) => "None".to_owned(),
            Some(Json::List(_) | Json::Object(_)) => return Ok(false),
        };
        if !is_vertex(&id)? {
            return Ok(false);
        }
    }
    Ok(true)
}
