use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_http::url_policy::destination::destination_allowed;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::CatalogMatch;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::wildcard_catalog::PatternCatalog;
use betterlite_router_ports::router_caches::reads::CatalogView;
use thiserror::Error;

use crate::state::ServerState;

// the embedding adapters whose URLs an expansion is checked against; wildcard rows of other providers stay unrouted
const ADAPTERS: [&str; 4] = ["azure_ai", "bedrock", "sagemaker", "huggingface"];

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
}

// a row the request names, rather than one a wildcard pattern expanded for it
fn plain(row: &Spec, group: &str) -> bool {
    let public = text(&row.model_info, "team_public_model_name");
    row.model_name == group
        || (!row.model_name.contains('*')
            && public.is_none_or(|name| name == group || !name.contains('*')))
}

pub(super) fn retain_adapted(rows: &mut Vec<Spec>, group: &str) {
    rows.retain(|row| {
        let (provider, _) = split(&row.litellm_params, litellm_model(row));
        plain(row, group) || provider.is_some_and(|slug| ADAPTERS.contains(&slug))
    });
}

// custom_llm_provider names the provider when set, else the text before the first slash does; the rest is what the adapter reads
fn split<'model>(
    params: &'model JsonObject,
    model: &'model str,
) -> (Option<&'model str>, &'model str) {
    let Some(provider) = text(params, "custom_llm_provider") else {
        return model
            .split_once('/')
            .map_or((None, model), |(slug, rest)| (Some(slug), rest));
    };
    let name = model
        .strip_prefix(provider)
        .and_then(|tail| tail.strip_prefix('/'));
    (Some(provider), name.unwrap_or(model))
}

// every expansion the catalog's pattern lookup produced for this request, each against the row that registered it
pub(super) fn checked(
    found: &CatalogMatch,
    team: Option<&str>,
    (router, view, _): CatalogView<'_>,
    server: &ServerState,
) -> Result<(), WildcardError> {
    let (group, pool) = (found.group.as_str(), found.candidates.deployments());
    if pool.iter().all(|row| plain(row, group)) {
        return Ok(());
    }
    let hosts = &server
        .config
        .sections
        .provider_url_destination
        .allowed_hosts;
    let provider = (router.inferred)(group);
    let matched = |patterns: &PatternCatalog| patterns.get_pattern_rows(group, provider.as_deref());
    let team_patterns = team.and_then(|id| view.team_pattern_routers.get(id));
    let expansions = matched(&view.pattern_router).or_else(|| matched(&team_patterns?.router));
    for (candidate, registered) in expansions.into_iter().flatten() {
        if let Some(template) = registered {
            expansion(&template, &candidate.model, hosts)?;
        }
    }
    Ok(())
}

fn expansion(
    template: &Spec,
    expanded: &str,
    hosts: &[AllowedDestination],
) -> Result<(), WildcardError> {
    let (params, configured) = (&template.litellm_params, litellm_model(template));
    let (provider, model) = split(params, expanded);
    if !configured.contains('*') || provider.is_none_or(|slug| !ADAPTERS.contains(&slug)) {
        return Ok(());
    }
    let (registered, pattern) = split(params, configured);
    if registered.is_some_and(|slug| Some(slug) != provider) {
        return Err(WildcardError::Provider);
    }
    if provider == Some("huggingface") {
        hub(pattern, model, hosts)?;
    }
    // URL parsing drops tabs and newlines and reads %2e as a dot, so either can hide a dot segment until the path is normalized
    let escapes = model.split(['/', '\\']).any(|segment| {
        let visible = segment.replace(['\t', '\n', '\r'], "").to_ascii_lowercase();
        matches!(visible.replace("%2e", ".").as_str(), "." | "..")
    });
    if escapes && provider != Some("azure_ai") {
        return Err(WildcardError::Path);
    }
    Ok(())
}

// a Hugging Face model URL replaces the inference URL, so only a template URL may yield one, and it keeps the template's prefix
fn hub(pattern: &str, model: &str, hosts: &[AllowedDestination]) -> Result<(), WildcardError> {
    let url = |value: &str| value.starts_with("http://") || value.starts_with("https://");
    let prefix = pattern.split_once('*').map_or(pattern, |(head, _)| head);
    // the prefix pins scheme, host and port only when a slash closes the authority before the first star
    let pinned = prefix
        .split_once("://")
        .is_some_and(|(_, rest)| rest.contains('/'));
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
