use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_http::url_path::quote_segment;
use betterlite_http::url_policy::destination::destination_allowed;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as Sent};
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::{Candidates, CatalogMatch};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::wildcard_catalog::PatternCatalog;
use betterlite_router_ports::router_caches::reads::CatalogView;
use thiserror::Error;

use super::vertex::{Settings, resolve};
use crate::server::chat_setup::entry::RowError;
use crate::state::ServerState;

type Resolved = (ChatDeployment, Settings);

#[derive(Debug, Error)]
pub(super) enum WildcardError {
    #[error("the wildcard expansion matches no deployment its pattern registered")]
    Unregistered,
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

// the registered row whose expansion is exactly this pool row, from the global patterns or, when those match nothing, the caller's team patterns
fn registration(
    row: &Spec,
    group: &str,
    team: Option<&str>,
    (router, view, _): CatalogView<'_>,
) -> Option<Spec> {
    let provider = (router.inferred)(group);
    let matched = |patterns: &PatternCatalog| {
        patterns
            .get_pattern_rows(group, provider.as_deref())
            .unwrap_or_default()
    };
    let team_patterns = team.and_then(|id| view.team_pattern_routers.get(id));
    let found = match (matched(&view.pattern_router), team_patterns) {
        (global, Some(patterns)) if global.is_empty() => matched(&patterns.router),
        (global, Some(_) | None) => global,
    };
    found.into_iter().find_map(|(candidate, registered)| {
        let template = registered?;
        let mut expanded = template.clone();
        let model = Json::Text(candidate.model);
        expanded.litellm_params.insert("model".to_owned(), model);
        (expanded == *row).then_some(template)
    })
}

// an expansion leaves the pool only when its registered row decodes to a provider no embedding adapter serves; a decoding failure stays so its error is reported if it wins
pub(super) fn retain_adapted(
    found: &mut CatalogMatch,
    team: Option<&str>,
    catalog: CatalogView<'_>,
    server: &ServerState,
) {
    let group = found.group.as_str();
    let costs = &server.executor.model_cost;
    let unsupported = |template: Spec| {
        resolve(server, &template)
            .is_ok_and(|(deployment, _)| Adapter::select(&deployment, costs).is_none())
    };
    if let Candidates::Pool(rows) = &mut found.candidates {
        rows.retain(|row| {
            plain(row, group) || !registration(row, group, team, catalog).is_some_and(&unsupported)
        });
    }
}

// the selected row; an expansion takes its registered row's resolved settings and only its model text from the request
pub(super) fn resolved(
    server: &ServerState,
    found: &CatalogMatch,
    row: &Spec,
    team: Option<&str>,
    catalog: CatalogView<'_>,
) -> Result<Resolved, WildcardError> {
    let group = found.group.as_str();
    if matches!(found.candidates, Candidates::Single(_)) || plain(row, group) {
        return resolve(server, row).map_err(WildcardError::from);
    }
    let template = registration(row, group, team, catalog).ok_or(WildcardError::Unregistered)?;
    let (mut deployment, settings) = resolve(server, &template)?;
    let costs = &server.executor.model_cost;
    let (owner, pattern) = Adapter::select(&deployment, costs)
        .map(|(adapter, name)| (adapter, name.to_owned()))
        .ok_or(WildcardError::Provider)?;
    let (configured, expanded) = (litellm_model(&template), litellm_model(row));
    let Sent::Unsupported { model } = &mut deployment.provider else {
        return Err(WildcardError::Provider);
    };
    // the resolver puts a custom_llm_provider prefix ahead of the model once, unless the model already starts with it
    let head = model
        .strip_suffix(configured)
        .ok_or(WildcardError::Provider)?;
    *model = if expanded.starts_with(head) {
        expanded.to_owned()
    } else {
        format!("{head}{expanded}")
    };
    expanded.clone_into(&mut deployment.litellm_model);
    let (adapter, name) = Adapter::select(&deployment, costs).ok_or(WildcardError::Provider)?;
    let (overrides, sections) = (&server.shared.config_sync, &server.config.sections);
    let live = overrides.runtime_overrides.provider_url_allowed_hosts();
    let startup = sections.provider_url_destination.allowed_hosts.as_slice();
    let hosts = live.as_deref().unwrap_or(startup);
    match (owner, adapter) {
        (Adapter::Foundry, Adapter::Foundry) => Ok(()),
        // botocore sends the identifier as one quoted path segment, so only a whole dot segment escapes
        (Adapter::Bedrock, Adapter::Bedrock) | (Adapter::Sagemaker, Adapter::Sagemaker) => {
            if matches!(quote_segment(name).as_str(), "." | "..") {
                Err(WildcardError::Path)
            } else {
                Ok(())
            }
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
    let trimmed = visible.trim_end_matches(|character: char| character <= ' ');
    let path = trimmed
        .split_once(['?', '#'])
        .map_or(trimmed, |(head, _)| head);
    let escapes = path.split(['/', '\\']).any(|segment| {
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
    let (prefix, starred) = pattern
        .split_once('*')
        .map_or((pattern, false), |(head, _)| (head, true));
    // a starred prefix pins scheme, host and port only when a path, query or fragment delimiter closes the authority before the star
    let pinned = !starred
        || prefix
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
