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
    #[error("the wildcard expansion matches no deployment its pattern registered")]
    Unregistered,
    #[error(transparent)]
    Row(#[from] RowError),
}

// the pool filters only drop rows, so a row equal to a registration's expansion is that expansion, whichever router the resolver took it from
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
    let team_rows = team_patterns.map_or_else(Vec::new, |patterns| matched(&patterns.router));
    let global = matched(&view.pattern_router);
    global
        .into_iter()
        .chain(team_rows)
        .find_map(|(candidate, registered)| {
            let template = registered?;
            let mut expanded = template.clone();
            let model = Json::Text(candidate.model);
            expanded.litellm_params.insert("model".to_owned(), model);
            (expanded == *row).then_some(template)
        })
}

// the lookups before the pattern stage return a row under a requested name, a row with no starred name, or a configured row by its backend model, all unchanged; a starred model_name registers a global pattern even beside a fixed team public name
fn expansion(group: &str, row: &Spec, (_, view, _): CatalogView<'_>) -> bool {
    let names = [
        Some(row.model_name.as_str()),
        text(&row.model_info, "team_public_model_name"),
    ];
    let named =
        names.contains(&Some(group)) || names.iter().flatten().all(|name| !name.contains('*'));
    let backend = litellm_model(row) == group && view.models.contains(row);
    !named && !backend
}

// an expansion leaves the pool only when its registered row decodes to a provider no embedding adapter serves; a decoding failure or a missing registration stays so its error is reported if it wins
pub(super) fn retain_adapted(
    found: &mut CatalogMatch,
    team: Option<&str>,
    catalog: CatalogView<'_>,
    server: &ServerState,
) {
    let group = found.group.as_str();
    let costs = &server.executor.model_cost;
    if let Candidates::Pool(rows) = &mut found.candidates {
        rows.retain(|row| {
            !(expansion(group, row, catalog)
                && registration(row, group, team, catalog).is_some_and(|template| {
                    resolve(server, &template)
                        .is_ok_and(|(deployment, _)| Adapter::select(&deployment, costs).is_none())
                }))
        });
    }
}

// resolving the registered row instead of the expanded one keeps a captured os.environ/ reference literal
pub(super) fn resolved(
    server: &ServerState,
    found: &CatalogMatch,
    row: &Spec,
    team: Option<&str>,
    catalog: CatalogView<'_>,
) -> Result<Resolved, WildcardError> {
    let expanded_row = match found.candidates {
        Candidates::Single(_) => false,
        Candidates::Pool(_) => expansion(&found.group, row, catalog),
    };
    if !expanded_row {
        return resolve(server, row).map_err(WildcardError::from);
    }
    // a cost-map reload can change the provider the pattern lookup qualified the request with, so an unpaired expansion is refused rather than trusted
    let template =
        registration(row, &found.group, team, catalog).ok_or(WildcardError::Unregistered)?;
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
