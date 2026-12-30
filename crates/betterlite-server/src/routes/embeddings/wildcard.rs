use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_http::url_policy::destination::destination_allowed;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as Sent};
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog as Catalog;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::{Candidates, CatalogMatch};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
use thiserror::Error;

use super::vertex::{Settings, resolve};
use crate::server::chat_setup::entry::RowError;
use crate::state::ServerState;

type Resolved = (ChatDeployment, Settings);

#[derive(Debug, Error)]
pub(super) enum WildcardError {
    #[error("the wildcard expansion leaves the provider its deployment configures")]
    Provider,
    #[error("the wildcard expansion leaves the origin or path prefix its deployment configures")]
    Origin,
    #[error(
        "the wildcard expansion targets a host provider_url_destination_allowed_hosts does not list"
    )]
    Host,
    #[error("the wildcard expansion holds a dot segment that would leave its deployment's path")]
    Path,
    #[error(transparent)]
    Row(#[from] RowError),
}

// a row the request names, rather than one a wildcard pattern expanded for it
fn plain(row: &Spec, group: &str) -> bool {
    let public = text(&row.model_info, "team_public_model_name");
    row.model_name == group
        || (!row.model_name.contains('*')
            && public.is_none_or(|name| name == group || !name.contains('*')))
}

// the row a pattern registered, resolved from its own configuration, with the adapter and model text its provider settles on
fn registered<'view>(
    server: &ServerState,
    view: &'view Catalog,
    row: &Spec,
) -> Result<(&'view Spec, (Adapter, String), Resolved), WildcardError> {
    let index = row.id().and_then(|id| view.id_index.get(id));
    let template = index
        .and_then(|at| view.models.get(*at))
        .ok_or(WildcardError::Provider)?;
    let resolved = resolve(server, template)?;
    let (adapter, pattern) =
        Adapter::select(&resolved.0, &server.executor.model_cost).ok_or(WildcardError::Provider)?;
    Ok((template, (adapter, pattern.to_owned()), resolved))
}

// a wildcard row stays in the pool only when the row it expands resolves to an embedding adapter
pub(super) fn retain_adapted(found: &mut CatalogMatch, server: &ServerState, view: &Catalog) {
    let group = found.group.as_str();
    if let Candidates::Pool(rows) = &mut found.candidates {
        rows.retain(|row| plain(row, group) || registered(server, view, row).is_ok());
    }
}

// the selected row, where an expansion takes its registered row's resolved settings and only its model text from the request
pub(super) fn resolved(
    server: &ServerState,
    view: &Catalog,
    row: &Spec,
    group: &str,
) -> Result<Resolved, WildcardError> {
    if plain(row, group) {
        return resolve(server, row).map_err(WildcardError::from);
    }
    let (template, (owner, pattern), (mut deployment, settings)) = registered(server, view, row)?;
    let (configured, expanded) = (litellm_model(template), litellm_model(row));
    let Sent::Unsupported { model } = &mut deployment.provider else {
        return Err(WildcardError::Provider);
    };
    // the resolver puts a custom_llm_provider prefix ahead of the model once, unless the model already starts with it
    let head = model
        .strip_suffix(configured)
        .ok_or(WildcardError::Provider)?;
    let sent = if expanded.starts_with(head) {
        expanded.to_owned()
    } else {
        format!("{head}{expanded}")
    };
    *model = sent;
    expanded.clone_into(&mut deployment.litellm_model);
    let (adapter, name) =
        Adapter::select(&deployment, &server.executor.model_cost).ok_or(WildcardError::Provider)?;
    let live = server
        .shared
        .config_sync
        .runtime_overrides
        .provider_url_allowed_hosts();
    let startup = &server
        .config
        .sections
        .provider_url_destination
        .allowed_hosts;
    let hosts = live.as_deref().unwrap_or(startup.as_slice());
    match (owner, adapter) {
        (Adapter::Foundry, Adapter::Foundry) => Ok(()),
        (Adapter::Bedrock, Adapter::Bedrock) | (Adapter::Sagemaker, Adapter::Sagemaker) => {
            dots(name)
        }
        (Adapter::HuggingFace, Adapter::HuggingFace) => {
            hub(&pattern, name, hosts).and_then(|()| dots(name))
        }
        (
            Adapter::Foundry | Adapter::Bedrock | Adapter::Sagemaker | Adapter::HuggingFace,
            Adapter::Foundry | Adapter::Bedrock | Adapter::Sagemaker | Adapter::HuggingFace,
        ) => Err(WildcardError::Provider),
    }?;
    Ok((deployment, settings))
}

// URL parsing drops tabs and newlines, trims trailing controls and spaces, and reads %2e as a dot and a backslash as a slash
fn dots(model: &str) -> Result<(), WildcardError> {
    let visible = model.replace(['\t', '\n', '\r'], "");
    let path = visible
        .split_once(['?', '#'])
        .map_or(visible.as_str(), |(head, _)| head);
    let mut segments = path
        .trim_end_matches(|character: char| character <= ' ')
        .split(['/', '\\']);
    let escapes = segments.any(|segment| {
        let folded = segment.to_ascii_lowercase().replace("%2e", ".");
        matches!(folded.as_str(), "." | "..")
    });
    if escapes {
        Err(WildcardError::Path)
    } else {
        Ok(())
    }
}

// a Hugging Face model URL replaces the inference URL, so only a template URL may yield one, and it keeps the template's prefix
fn hub(pattern: &str, model: &str, hosts: &[AllowedDestination]) -> Result<(), WildcardError> {
    let url = |value: &str| value.starts_with("http://") || value.starts_with("https://");
    let prefix = pattern.split_once('*').map_or(pattern, |(head, _)| head);
    // the prefix pins scheme, host and port only when a path, query or fragment delimiter closes the authority before the first star
    let pinned = prefix
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains(['/', '?', '#']));
    match (url(pattern), url(model)) {
        (false, false) => Ok(()),
        (true, true) if pinned && model.starts_with(prefix) => {
            if destination_allowed(model, hosts) {
                Ok(())
            } else {
                Err(WildcardError::Host)
            }
        }
        (true, true | false) | (false, true) => Err(WildcardError::Origin),
    }
}
