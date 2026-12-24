use std::collections::BTreeMap;

use betterlite_models::decisions::Json;

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::error::CatalogLookupError;
use crate::deployment_catalog::scope::{across_teams, all_deployments, litellm_model};
use crate::deployment_catalog::types::{
    AliasSource, AliasStep, CandidateView, Candidates, CatalogMatch, LookupRequest,
};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::wildcard_catalog::PatternCatalog;

const STRATEGY_MARKER_PREFIX: &str = "auto_router/";

#[derive(Clone, Copy)]
struct Screening<'team>(Option<&'team str>, bool);

const fn matched(
    group: String,
    found: Vec<DeploymentSpec>,
    aliases: Vec<AliasStep>,
) -> CatalogMatch {
    CatalogMatch {
        group,
        candidates: Candidates::Pool(found),
        aliases,
    }
}

pub struct CatalogResolver<'catalog> {
    pub catalog: &'catalog DeploymentCatalog,
    pub model_group_alias: &'catalog BTreeMap<String, String>,
    pub model_alias_map: &'catalog BTreeMap<String, String>,
    pub view: &'catalog dyn CandidateView,
}

impl CatalogResolver<'_> {
    // resolve_model_group_alias: a target that is empty rewrites nothing.
    fn group_alias(&self, model: &str) -> Option<&str> {
        self.model_group_alias
            .get(model)
            .map(String::as_str)
            .filter(|target| !target.is_empty())
    }

    fn by_litellm_model(&self, model: &str) -> Vec<DeploymentSpec> {
        self.catalog
            .models
            .iter()
            .filter(|spec| litellm_model(spec) == model)
            .cloned()
            .collect()
    }

    // Router._filter_reserved_deployments and _drop_strategy_markers; only a pending compaction keeps markers.
    fn reserved(
        &self,
        model: &str,
        deployments: Vec<DeploymentSpec>,
        screen: Screening<'_>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        let (markers, selectable): (Vec<_>, Vec<_>) = deployments
            .into_iter()
            .partition(|spec| litellm_model(spec).starts_with(STRATEGY_MARKER_PREFIX));
        let kept = if !selectable.is_empty() || markers.is_empty() {
            selectable
        } else if screen.1 {
            markers
        } else {
            return Err(CatalogLookupError::OnlyStrategyMarkers {
                model: model.to_owned(),
            });
        };
        self.view.filter_reserved(kept, screen.0)
    }

    pub fn deployments_for_request(
        &self,
        request: &LookupRequest<'_>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        let name = self.group_alias(request.model).unwrap_or(request.model);
        let team_id = request.authority.team_id.filter(|team| !team.is_empty());
        let found = all_deployments(self.catalog, name, team_id);
        if !found.is_empty() || team_id.is_some() || !request.authority.proxy_admin {
            return Ok(found);
        }
        across_teams(self.catalog, name)
    }

    // The model id arm of Router._common_checks_available_deployment: a model that is no group name but a deployment id.
    fn by_deployment_id(
        &self,
        model: &str,
        screen: Screening<'_>,
    ) -> Result<Option<CatalogMatch>, CatalogLookupError> {
        if self.catalog.model_names.contains(model) {
            return Ok(None);
        }
        let Some(registered) = self
            .catalog
            .id_index
            .get(model)
            .and_then(|index| self.catalog.models.get(*index))
        else {
            return Ok(None);
        };
        let group = litellm_model(registered).to_owned();
        let kept = self.reserved(&group, vec![registered.clone()], screen)?;
        let aliases = vec![AliasStep {
            source: AliasSource::DeploymentId,
            from: model.to_owned(),
            to: group.clone(),
        }];
        // LiteLLM indexes [0] of this list and fails with a 500 when the reservation filter empties it
        let Some(only) = kept.into_iter().next() else {
            return Err(CatalogLookupError::NoHealthyDeployments { model: group });
        };
        Ok(Some(CatalogMatch {
            group,
            candidates: Candidates::Single(Box::new(only)),
            aliases,
        }))
    }

    pub fn resolve(&self, request: &LookupRequest<'_>) -> Result<CatalogMatch, CatalogLookupError> {
        let team_id = request.authority.team_id.filter(|team| !team.is_empty());
        let screen = Screening(team_id, false);
        self.resolve_screened(request, screen)
    }

    // a compaction-pending request may select a group whose only deployments are strategy markers
    pub fn resolve_compaction(
        &self,
        request: &LookupRequest<'_>,
    ) -> Result<CatalogMatch, CatalogLookupError> {
        let team_id = request.authority.team_id.filter(|team| !team.is_empty());
        let screen = Screening(team_id, true);
        self.resolve_screened(request, screen)
    }

    fn resolve_screened(
        &self,
        request: &LookupRequest<'_>,
        screen: Screening<'_>,
    ) -> Result<CatalogMatch, CatalogLookupError> {
        let mut model = request.model.to_owned();
        let mut aliases = Vec::new();
        if request.specific_deployment {
            let found = self.reserved(&model, self.by_litellm_model(&model), screen)?;
            return Ok(matched(model, found, aliases));
        }
        if let Some(found) = self.by_deployment_id(&model, screen)? {
            return Ok(found);
        }
        if let Some(target) = self.group_alias(&model) {
            aliases.push(AliasStep {
                source: AliasSource::ModelGroupAlias,
                from: model.clone(),
                to: target.to_owned(),
            });
            target.clone_into(&mut model);
        }
        let grouped = self.view.routing_group(&model, screen.0);
        if grouped.is_none()
            && let Some(found) = early_deployments(
                self.catalog,
                &|name: &str| self.view.inferred_provider(name),
                &model,
                screen.0,
                request.authority.proxy_admin,
            )?
        {
            let kept = self.reserved(&model, found, screen)?;
            return Ok(matched(model, kept, aliases));
        }
        self.named_pool(model, grouped, screen, aliases)
    }

    // The group or name lookup, retried by litellm model, then screened; the flag says a non-empty source was emptied by the screens.
    fn first_pass(
        &self,
        model: &str,
        grouped: Option<Vec<DeploymentSpec>>,
        screen: Screening<'_>,
    ) -> Result<(Vec<DeploymentSpec>, bool), CatalogLookupError> {
        let mut source = grouped.unwrap_or_else(|| all_deployments(self.catalog, model, screen.0));
        if source.is_empty() {
            source = self.by_litellm_model(model);
        }
        let had_source = !source.is_empty();
        let screened = self.reserved(
            model,
            self.view.filter_access_groups(model, source, screen.0),
            screen,
        )?;
        let emptied = had_source && screened.is_empty();
        Ok((screened, emptied))
    }

    // The model-name arm: the group or name lookup, the litellm-model retry, the default fallback and the model_alias_map.
    fn named_pool(
        &self,
        mut model: String,
        grouped: Option<Vec<DeploymentSpec>>,
        screen: Screening<'_>,
        mut aliases: Vec<AliasStep>,
    ) -> Result<CatalogMatch, CatalogLookupError> {
        let (mut healthy, access_emptied) = self.first_pass(&model, grouped, screen)?;
        if healthy.is_empty() {
            if !access_emptied && let Some(fallback) = self.view.default_fallback() {
                model = fallback;
                healthy = self.reserved(
                    &model,
                    self.view.filter_access_groups(
                        &model,
                        all_deployments(self.catalog, &model, screen.0),
                        screen.0,
                    ),
                    screen,
                )?;
            }
            if healthy.is_empty() {
                return Err(CatalogLookupError::NoHealthyDeployments { model });
            }
        }
        if let Some(mapped) = self.model_alias_map.get(&model) {
            aliases.push(AliasStep {
                source: AliasSource::ModelAliasMap,
                from: model.clone(),
                to: mapped.clone(),
            });
            model.clone_from(mapped);
        }
        Ok(matched(model, healthy, aliases))
    }
}

// The rows a pattern router registered for the request, each carrying the provider model the caller asked for; a candidate whose deployment never joined the model list has nothing to serve.
fn pattern_rows(
    provider: Option<&str>,
    router: &PatternCatalog,
    model: &str,
) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
    router
        .get_pattern_rows(model, provider)
        .unwrap_or_default()
        .into_iter()
        .map(|(candidate, deployment)| {
            let mut spec = deployment.ok_or_else(|| CatalogLookupError::UnindexedCandidate {
                model_id: candidate.model_id.clone(),
            })?;
            spec.litellm_params
                .insert("model".to_owned(), Json::Text(candidate.model));
            Ok(spec)
        })
        .collect()
}

// Router._try_early_resolve_deployments_for_model_not_in_names for a read-only caller: team rows, then patterns, then the team's patterns; default_deployment is commented out at the pin.
pub fn early_deployments(
    catalog: &DeploymentCatalog,
    inferred_provider: &dyn Fn(&str) -> Option<String>,
    model: &str,
    team_id: Option<&str>,
    proxy_admin: bool,
) -> Result<Option<Vec<DeploymentSpec>>, CatalogLookupError> {
    if catalog.model_names.contains(model) {
        return Ok(None);
    }
    let named = match team_id {
        Some(team) => all_deployments(catalog, model, Some(team)),
        None if proxy_admin => across_teams(catalog, model)?,
        None => Vec::new(),
    };
    if !named.is_empty() {
        return Ok(Some(named));
    }
    let provider = inferred_provider(model);
    let mut pool = pattern_rows(provider.as_deref(), &catalog.pattern_router, model)?;
    if pool.is_empty()
        && let Some(patterns) = team_id.and_then(|team| catalog.team_pattern_routers.get(team))
    {
        pool = pattern_rows(provider.as_deref(), &patterns.router, model)?;
    }
    Ok(Some(pool).filter(|found| !found.is_empty()))
}

// get_deployments_by_pattern's rows from the global router and the caller's team router, each carrying the requested provider model.
pub fn pattern_deployments(
    catalog: &DeploymentCatalog,
    inferred_provider: &dyn Fn(&str) -> Option<String>,
    model: &str,
    team_id: Option<&str>,
) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
    let provider = inferred_provider(model);
    let mut found = pattern_rows(provider.as_deref(), &catalog.pattern_router, model)?;
    if let Some(patterns) = team_id.and_then(|team| catalog.team_pattern_routers.get(team)) {
        let team_rows = pattern_rows(provider.as_deref(), &patterns.router, model)?;
        found.extend(team_rows);
    }
    Ok(found)
}
