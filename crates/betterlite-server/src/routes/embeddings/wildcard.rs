use betterlite_config::sections::deployment_request_params::EmbeddingDefaults;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::url_path::quote_segment;
use betterlite_http::url_policy::destination::destination_allowed;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as Sent};
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::{Candidates, CatalogMatch, LookupRequest};
use betterlite_router::deployment_credentials::selection::SelectedDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::wildcard_catalog::Candidate;
use betterlite_router_ports::router_caches::reads::CatalogView;
use serde::de::Error as _;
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

pub(super) enum Source {
    Direct,
    Pattern(Vec<SelectedDeployment>),
}

pub(super) fn candidates(
    (router, view, indexes): CatalogView<'_>,
    lookup: &LookupRequest<'_>,
    server: &ServerState,
) -> Result<(CatalogMatch, Source), LookupError> {
    let (mut found, pattern) = router.resolve_candidates(view, indexes, lookup)?;
    let Some(matches) = pattern else {
        return Ok((found, Source::Direct));
    };
    let mut pairs = Vec::new();
    let mut registrations = matches.into_iter();
    if let Candidates::Pool(rows) = &mut found.candidates {
        // Only strategy markers can have dropped out of the catalog's ordered matches.
        for row in &mut *rows {
            let pair = registrations
                .find_map(|entry| registration(row, entry))
                .ok_or_else(|| LookupError::UnindexedCandidate {
                    model_id: row.id().map(str::to_owned),
                })?;
            // Filter and shuffle registrations so identical expansions cannot swap templates.
            row.clone_from(&pair.deployment);
            pairs.push(pair);
        }
        let costs = &server.executor.model_cost;
        rows.retain(|row| {
            !resolve(server, row)
                .is_ok_and(|(deployment, _)| Adapter::select(&deployment, costs).is_none())
        });
    }
    Ok((found, Source::Pattern(pairs)))
}

fn registration(
    row: &Spec,
    (candidate, registered): (Candidate, Option<Spec>),
) -> Option<SelectedDeployment> {
    let template = registered?;
    let mut expanded = template.clone();
    let model = Json::Text(candidate.model.clone());
    expanded.litellm_params.insert("model".to_owned(), model);
    (expanded == *row).then_some(SelectedDeployment {
        deployment: template,
        model: candidate.model,
    })
}

// Resolving the registered row keeps a captured os.environ/ reference literal.
pub(super) fn resolved(
    server: &ServerState,
    row: &Spec,
    source: &Source,
) -> Result<Resolved, WildcardError> {
    let Source::Pattern(pairs) = source else {
        return resolve(server, row).map_err(WildcardError::from);
    };
    let pair = pairs
        .iter()
        .find(|pair| &pair.deployment == row)
        .ok_or(WildcardError::Unregistered)?;
    let (mut deployment, settings) = resolve(server, row)?;
    let costs = &server.executor.model_cost;
    let (owner, pattern) = Adapter::select(&deployment, costs)
        .map(|(adapter, name)| (adapter, name.to_owned()))
        .ok_or(WildcardError::Provider)?;
    let (configured, expanded) = (litellm_model(row), pair.model.as_str());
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
    validate(server, (owner, &pattern), (adapter, name))?;
    Ok((deployment, settings))
}

fn validate(
    server: &ServerState,
    (owner, pattern): (Adapter, &str),
    (adapter, name): (Adapter, &str),
) -> Result<(), WildcardError> {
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
            hub(pattern, name, hosts).and_then(|()| dots(name))
        }
        (
            Adapter::Foundry | Adapter::Bedrock | Adapter::Sagemaker | Adapter::HuggingFace,
            Adapter::Foundry | Adapter::Bedrock | Adapter::Sagemaker | Adapter::HuggingFace,
        ) => Err(WildcardError::Provider),
    }
}

// The gateway requires a single ID even where the standalone planner would quote a slash or fall back on an empty override.
pub(super) fn bedrock(
    model: &str,
    request: &EmbeddingRequest,
    defaults: &EmbeddingDefaults,
) -> Result<(), EmbeddingError> {
    if model.contains("async_invoke/") {
        return Ok(());
    }
    let saved;
    let id = match request.passthrough.get("model_id") {
        Some(value) if !value.is_null() => value.as_str(),
        Some(_) | None => {
            saved = serde_json::to_value(defaults)
                .map_err(|source| EmbeddingError::Encode { source })?;
            saved.get("model_id").map_or(Some(model), JsonValue::as_str)
        }
    };
    if id.is_none_or(|value| value.is_empty() || value.contains(['/', '\\'])) {
        return Err(EmbeddingError::Body {
            source: serde_json::Error::custom("model_id must be one nonempty path segment"),
        });
    }
    Ok(())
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
