use betterlite_auth::auth_identity::records::Principal;
use betterlite_models::resolution::ResolutionContext;

use super::error::{Refusal, UploadPolicyError};
use crate::api::executed_batch_input::provider::{
    FilesApiProbe, executed_provider_of, resolve_executed_provider,
};
use crate::api::file_credentials::catalog::CredentialCatalog;
use crate::api::file_credentials::routing::{ModelGrant, authorize_model_for_key};
use crate::api::model_credentials::CredentialSource;

// _litellm_executed_batch_input_model's arguments; explicit_storage is a target_storage other than empty or default
pub struct ExecutedSelection<'request> {
    pub purpose: &'request str,
    pub model: Option<&'request str>,
    pub target_model_names: &'request [String],
    pub principal: &'request Principal,
    pub team_id: Option<&'request str>,
    pub explicit_storage: Option<&'request str>,
}

// B1048's probe of an upstream's Files API and the provider resolution it reads the deployment with
#[derive(Clone, Copy)]
pub struct ExecutedProbe<'deps> {
    pub probe: &'deps dyn FilesApiProbe,
    pub context: &'deps ResolutionContext<'deps>,
}

type SelectionError<Catalog, Grants> =
    UploadPolicyError<<Catalog as CredentialSource>::Error, <Grants as ModelGrant<Catalog>>::Error>;

// _litellm_executed_batch_input_model: the one model whose batch LiteLLM runs itself, if this upload is its input file
pub async fn executed_batch_input_model<Catalog, Grants>(
    router: Option<&Catalog>,
    grants: &Grants,
    probe: ExecutedProbe<'_>,
    selection: &ExecutedSelection<'_>,
) -> Result<Option<String>, SelectionError<Catalog, Grants>>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
{
    let Some(catalog) = router else {
        return Ok(None);
    };
    let candidates: Vec<&str> = selection.model.map_or_else(
        || {
            selection
                .target_model_names
                .iter()
                .map(String::as_str)
                .collect()
        },
        |model| vec![model],
    );
    authorize_executed(catalog, grants, &candidates, probe, selection).await?;
    if selection.explicit_storage.is_some() {
        return Ok(None);
    }
    let mut executed = Vec::new();
    for candidate in &candidates {
        let team_id = selection.team_id;
        let provider =
            resolve_executed_provider(catalog, candidate, team_id, probe.probe, probe.context)
                .await
                .map_err(|source| UploadPolicyError::Source {
                    model: (*candidate).to_owned(),
                    source,
                })?;
        if provider.is_some() {
            executed.push(*candidate);
        }
    }
    executed_choice(selection.purpose, &candidates, &executed).map_err(UploadPolicyError::from)
}

// the executed candidates decide: none, the one batch model, or a refusal naming them
fn executed_choice(
    purpose: &str,
    candidates: &[&str],
    executed: &[&str],
) -> Result<Option<String>, Refusal> {
    let Some(first) = executed.first() else {
        return Ok(None);
    };
    let names = executed.join(", ");
    if purpose != "batch" {
        let message = format!(
            "The server behind {names} has no Files API, so LiteLLM keeps only batch input files for it and runs the batch itself: upload with purpose=batch; got purpose={purpose}"
        );
        return Err(Refusal(message, "purpose"));
    }
    if candidates.len() == 1 {
        return Ok(Some((*first).to_owned()));
    }
    let message = format!(
        "LiteLLM runs batches for {names} itself and keeps their input files, so a batch input file can target only that one model; got target_model_names={}",
        candidates.join(", ")
    );
    Err(Refusal(message, "target_model_names"))
}

// every candidate known as an executed provider is granted first, so explicit storage is no way around a forbidden model
async fn authorize_executed<Catalog, Grants>(
    catalog: &Catalog,
    grants: &Grants,
    candidates: &[&str],
    probe: ExecutedProbe<'_>,
    selection: &ExecutedSelection<'_>,
) -> Result<(), SelectionError<Catalog, Grants>>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
{
    let mut known = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let credentials = catalog
            .credentials_with_provider(candidate, selection.team_id)
            .map_err(|source| UploadPolicyError::Source {
                model: (*candidate).to_owned(),
                source,
            })?;
        if credentials.is_some_and(|values| executed_provider_of(&values, probe.context).is_some())
        {
            known.push(*candidate);
        }
    }
    for candidate in known {
        authorize_model_for_key(Some(catalog), grants, candidate, selection.principal)
            .await
            .map_err(UploadPolicyError::Unauthorized)?;
    }
    Ok(())
}
