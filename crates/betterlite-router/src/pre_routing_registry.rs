pub mod attempt;
pub mod bindings;
#[cfg(any(test, feature = "testing"))]
pub mod support;
mod tests;
use self::attempt::stamp;
use self::bindings::{Bindings, session};
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::error::CatalogLookupError as LookupError;
use crate::deployment_catalog::scope::{across_teams, all_deployments, litellm_model};
use crate::deployment_catalog::types::Authority;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use crate::quality_router::QualityRouter;
use crate::router_predicates::JsonMap;
use crate::semantic_router::service::RouteEmbedder;
use crate::strategy_registration::complexity::ComplexityStrategy;
use crate::strategy_registration::registry::{AdaptiveEntry, Registries, Registry, SemanticEntry};
use crate::strategy_router_kind::AUTO_ROUTER_MODEL_PREFIX;
use crate::tag_matchers::candidates::is_valid_deployment_tag as matches_tags;
use crate::tag_routing::deployment::TagDeployment;
use betterlite_config::sections::tag_routing::Settings;
use betterlite_models::decisions::Json;
use indexmap::IndexSet;
use std::sync::Arc;
pub enum Strategy<'view, E: RouteEmbedder + 'static> {
    Semantic(&'view SemanticEntry<E>),
    Complexity(&'view ComplexityStrategy),
    Adaptive(&'view AdaptiveEntry),
    Quality(&'view QualityRouter),
}
pub struct Choice<'view, E: RouteEmbedder + 'static> {
    pub strategy: Strategy<'view, E>,
    pub tags: &'view [String],
    pub matched: bool,
    pub marker: Option<DeploymentSpec>,
}
pub struct Snapshot<E: RouteEmbedder + 'static> {
    pub strategies: Arc<Registries<E>>,
    pub catalog: Arc<DeploymentCatalog>,
    pub aliases: AliasMap,
    pub settings: Settings,
}
#[derive(Default)]
pub struct Request<'call> {
    pub authority: Authority<'call>,
    pub tags: Vec<String>,
    pub filter: bool,
    pub compaction: bool,
}
type Slot<'view, E> = (&'view [String], Strategy<'view, E>);
impl<E: RouteEmbedder + 'static> Snapshot<E> {
    fn empty(&self) -> bool {
        let sets = &self.strategies;
        sets.semantic.entries.is_empty()
            && sets.complexity.entries.is_empty()
            && sets.quality.entries.is_empty()
            && sets.adaptive.entries.is_empty()
    }
    fn registered<'name>(&'name self, name: &'name str) -> &'name str {
        self.aliases
            .get(name)
            .and_then(AliasTarget::resolved)
            .unwrap_or(name)
    }
    fn candidates(&self, rows: &[DeploymentSpec], model: &str) -> Vec<Slot<'_, E>> {
        let mut names: IndexSet<_> = rows.iter().map(|row| row.model_name.as_str()).collect();
        if names.is_empty() {
            names.insert(model);
        }
        let sets = &self.strategies;
        let mut pool = Vec::new();
        Self::gather(&mut pool, &names, &sets.semantic, Strategy::Semantic);
        Self::gather(&mut pool, &names, &sets.complexity, Strategy::Complexity);
        Self::gather(&mut pool, &names, &sets.adaptive, Strategy::Adaptive);
        Self::gather(&mut pool, &names, &sets.quality, Strategy::Quality);
        pool
    }
    pub fn select(
        &self,
        model: &str,
        call: &Request<'_>,
    ) -> Result<Option<Choice<'_, E>>, LookupError> {
        if self.empty() {
            return Ok(None);
        }
        let name = self.registered(model);
        let team = call.authority.team_id.filter(|id| !id.is_empty());
        let mut rows = all_deployments(&self.catalog, name, team);
        if rows.is_empty() && team.is_none() && call.authority.proxy_admin {
            rows = across_teams(&self.catalog, name)?;
        }
        let pool = self.candidates(&rows, model);
        let count = rows.len();
        rows.retain(|row| litellm_model(row).starts_with(AUTO_ROUTER_MODEL_PREFIX));
        let plain = rows.len() != count;
        let filter = call.filter || self.settings.enable_tag_filtering == Some(true);
        let skip = filter && plain && pool.iter().all(|slot| !slot.0.is_empty());
        let any = self.settings.tag_filtering_match_any;
        let best = pool
            .into_iter()
            .filter_map(|slot| match matches_tags(slot.0, &call.tags, any) {
                true => Some((0_u8, slot)),
                false if slot.0.iter().any(|tag| tag == "default") => Some((1, slot)),
                false if skip => None,
                false => Some((2, slot)),
            })
            .min_by_key(|(priority, _)| *priority);
        let Some((priority, (tags, strategy))) = best else {
            return Ok(None);
        };
        let marker = rows
            .iter()
            .find(|row| TagDeployment::from_spec(row).tags == tags)
            .or_else(|| rows.first())
            .cloned();
        Ok(Some(Choice {
            strategy,
            tags,
            marker,
            matched: priority == 0,
        }))
    }
    pub async fn resolve(
        &self,
        model: &str,
        kwargs: &mut JsonMap,
        store: &Bindings<'_>,
        request: &Request<'_>,
    ) -> Result<String, LookupError> {
        let requested = self.registered(model).to_owned();
        if request.compaction || self.empty() {
            return Ok(requested);
        }
        let Some((key, agent)) = session(kwargs) else {
            return Ok(requested);
        };
        if agent {
            let Some(alias) = store.read(&key).await else {
                return Ok(requested);
            };
            let name = self.registered(&alias).to_owned();
            if self.select(&name, request)?.is_none() {
                store.save(&key, None).await;
                return Ok(requested);
            }
            store.save(&key, Some(&alias)).await;
            stamp(kwargs, "model_group", Some(Json::Text(alias)));
            return Ok(name);
        }
        if self.select(&requested, request)?.is_some() {
            store.save(&key, Some(model)).await;
        }
        Ok(requested)
    }
    fn gather<'view, S>(
        pool: &mut Vec<Slot<'view, E>>,
        names: &IndexSet<&str>,
        registry: &'view Registry<S>,
        wrap: fn(&'view S) -> Strategy<'view, E>,
    ) {
        for name in names {
            for entry in registry.entries.get(*name).into_iter().flatten() {
                pool.push((&entry.tags, wrap(&entry.strategy)));
            }
        }
    }
}
