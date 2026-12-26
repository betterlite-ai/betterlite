pub mod rows;
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_anthropic::headers::HeadersError;
use betterlite_auth::auth_model_lists::complete_list::{ListingRequest, get_complete_model_list};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_models::resolution::ResolutionError;
use betterlite_router::cooldown_state::filter::fully_blocked_model_names;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;

use super::ModelListingError;
use super::access::{ListingSources, RouterCatalog};
use super::available::{AvailableModelsRequest, available_models_for_user};
use super::caller_aliases::{CallerAliases, alias_listing_entries, alias_target};
use super::info::validate_model_access;
use super::team_names::{internal_to_public, listing_entries, resolve_public_name};
use crate::model_visibility::discoverable::undiscoverable_model_names;

pub async fn authorized_names(
    auth: &UserAPIKeyAuth,
    request: &AvailableModelsRequest<'_>,
    sources: &ListingSources<'_>,
    expanded: bool,
) -> Result<Vec<String>, ModelListingError> {
    if !expanded {
        return available_models_for_user(auth, request, sources).await;
    }
    let catalog = RouterCatalog::read(sources.router);
    let mut flags = request.flags;
    flags.infer_model_from_keys = false;
    let listing = ListingRequest {
        key_models: &[],
        team_models: &[],
        user_model: None,
        team_id: None,
        model_access_groups: &catalog.access_groups,
        flags,
    };
    Ok(get_complete_model_list(
        &catalog.model_names,
        &listing,
        &sources.expansion_context(),
    )?)
}

pub struct View<'request> {
    pub auth: &'request UserAPIKeyAuth,
    pub team_id: Option<&'request str>,
    pub deployments: &'request [DeploymentSpec],
    pub public_names: bool,
    pub aliases: &'request CallerAliases,
}

pub type Entries = Vec<(String, String)>;

pub struct Candidates {
    names: Vec<String>,
    entries: Entries,
    translation: BTreeMap<String, String>,
}

impl View<'_> {
    pub fn candidates(
        &self,
        mut names: Vec<String>,
        lookup: Option<&CatalogLookup<'_>>,
        mut hidden: BTreeSet<String>,
        retrieve: bool,
    ) -> Result<Candidates, LookupError> {
        if let Some(router) = lookup {
            // Alias and routing-group rows have their own names in the router's complete list.
            hidden.extend(fully_blocked_model_names(
                &router.get_model_list(None, None)?,
            ));
        }
        if !retrieve {
            hidden.extend(undiscoverable_model_names(
                &names,
                lookup,
                self.auth,
                self.team_id,
            )?);
        }
        names.retain(|name| !hidden.contains(name));
        let entries = listing_entries(&names, self.deployments, self.public_names);
        Ok(Candidates {
            names,
            entries,
            translation: internal_to_public(self.deployments, self.public_names),
        })
    }

    pub fn resolve(
        &self,
        requested: &str,
        candidates: &Candidates,
        lookup: Option<&CatalogLookup<'_>>,
    ) -> Result<(String, String), ViewError> {
        // Undiscoverable names are retrievable but cannot shadow an advertised alias.
        let names = &candidates.names;
        let unavailable = undiscoverable_model_names(names, lookup, self.auth, self.team_id)?;
        let visible = names
            .iter()
            .filter(|name| !unavailable.contains(*name))
            .cloned()
            .collect::<Vec<_>>();
        let listed = listing_entries(&visible, self.deployments, self.public_names)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let target = alias_target(requested, self.aliases, &listed);
        let resolved = resolve_public_name(
            target.as_deref().unwrap_or(requested),
            names,
            self.deployments,
            self.public_names,
        );
        validate_model_access(&resolved, names)?;
        let response = if target.is_some() {
            requested.to_owned()
        } else {
            candidates
                .translation
                .get(&resolved)
                .map_or_else(|| requested.to_owned(), Clone::clone)
        };
        Ok((response, resolved))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ViewError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Provider(#[from] ResolutionError),
    #[error(transparent)]
    Timestamp(#[from] HeadersError),
    #[error(transparent)]
    Lookup(#[from] LookupError),
    #[error(transparent)]
    Listing(#[from] ModelListingError),
}

impl Candidates {
    #[must_use]
    pub fn response_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|(response, _)| response.clone())
            .collect()
    }

    pub fn apply_callbacks(&mut self, mut hidden: BTreeSet<String>, aliases: Option<&AliasMap>) {
        if hidden.is_empty() {
            return;
        }
        if let Some(groups) = aliases {
            let removed: Vec<_> = groups
                .iter()
                .filter_map(|(alias, target)| {
                    let name = target.resolved()?;
                    let public = self.translation.get(name).map_or(name, String::as_str);
                    hidden.contains(public).then(|| alias.clone())
                })
                .collect();
            hidden.extend(removed);
        }
        self.entries.retain(|(id, _)| !hidden.contains(id));
        self.names
            .retain(|name| !hidden.contains(self.translation.get(name).unwrap_or(name)));
    }

    #[must_use]
    pub fn listing(self, aliases: Option<&CallerAliases>) -> Entries {
        match aliases {
            Some(maps) => alias_listing_entries(&self.entries, maps),
            None => self.entries,
        }
    }
}
