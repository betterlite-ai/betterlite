use std::collections::BTreeSet;
use std::slice::from_ref;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::types::ModelDeployment;
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget, from_config};
use indexmap::IndexMap;

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::listing::hidden_by_listing_callbacks;

// LiteLLM's three listing filters over one snapshot of the callback capabilities and the alias table
pub struct ListingFilters {
    capabilities: Arc<CallbackCapabilities>,
    aliases: AliasMap,
}

impl ListingFilters {
    #[must_use]
    pub fn new(
        capabilities: Arc<CallbackCapabilities>,
        aliases: &IndexMap<String, GroupAlias>,
    ) -> Self {
        Self {
            capabilities,
            aliases: from_config(aliases),
        }
    }

    // _names_hidden_by_listing_callbacks: the callbacks' names plus every alias whose target they hide
    pub async fn hidden_listing_names(
        &self,
        auth: &UserAPIKeyAuth,
        names: &[String],
    ) -> Result<BTreeSet<String>, ProxyHookError> {
        let answered = hidden_by_listing_callbacks(auth, names, &self.capabilities).await?;
        if answered.is_empty() {
            return Ok(answered);
        }
        let mut hidden = answered;
        for alias in self.aliases.keys() {
            let Some(target) = self.aliases.get(alias).and_then(AliasTarget::resolved) else {
                continue;
            };
            // the typed config's internal-to-public map is the identity, so the target is its public name
            if hidden.contains(target) {
                hidden.insert(alias.clone());
            }
        }
        Ok(hidden)
    }

    // _entries_kept_by_listing_callbacks: the id of each entry is the name the callbacks see
    pub async fn kept_listing_entries(
        &self,
        auth: &UserAPIKeyAuth,
        entries: &[(String, String)],
    ) -> Result<Vec<(String, String)>, ProxyHookError> {
        let ids: Vec<String> = entries
            .iter()
            .map(|(response_id, _name)| response_id.clone())
            .collect();
        let hidden = self.hidden_listing_names(auth, &ids).await?;
        if hidden.is_empty() {
            return Ok(entries.to_vec());
        }
        Ok(entries
            .iter()
            .filter(|(response_id, _name)| !hidden.contains(response_id))
            .cloned()
            .collect())
    }

    // _deployment_hidden_by_listing_callbacks: the listed name is the deployment's own model group
    pub async fn deployment_hidden(
        &self,
        deployment: &ModelDeployment,
        auth: &UserAPIKeyAuth,
    ) -> Result<bool, ProxyHookError> {
        let listed = deployment.model_name.clone();
        let hidden = self.hidden_listing_names(auth, from_ref(&listed)).await?;
        let answer = hidden.contains(&listed);
        Ok(answer)
    }
}
