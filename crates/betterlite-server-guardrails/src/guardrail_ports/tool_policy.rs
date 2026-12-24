use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_policy_support::extract::{
    ToolNameExtractors, ToolRouteCallTypes, extract_request_tool_names,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::ToolOutputPolicy;
use betterlite_guardrails::tool_policy::{
    POLICY_TRUSTED, POLICY_UNTRUSTED, RequestToolNames, ToolPolicyLookup,
};
use betterlite_models::model_registration::JsonObject;

use super::error::GuardrailPortError;
use crate::failure_hook::lift::call_type_name;

pub struct StoreToolPolicies {
    pub registry: Arc<Mutex<ToolPolicyRegistry>>,
}

impl ToolPolicyLookup for StoreToolPolicies {
    fn is_initialized(&self) -> bool {
        self.registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .initialized
    }

    fn effective_policies(
        &self,
        tool_names: &[String],
        key_permission_id: Option<&str>,
        team_permission_id: Option<&str>,
    ) -> BTreeMap<String, String> {
        let policies = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .effective_policies(tool_names, key_permission_id, team_permission_id);
        policies
            .into_iter()
            .map(|(name, policy)| (name, policy.as_str().to_owned()))
            .collect()
    }

    fn output_policy(&self, tool_name: &str) -> String {
        let policy = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .output_policy(tool_name);
        match policy {
            ToolOutputPolicy::Trusted => POLICY_TRUSTED.to_owned(),
            ToolOutputPolicy::Untrusted => POLICY_UNTRUSTED.to_owned(),
        }
    }
}

#[derive(Debug)]
struct ToolRoutes(RouteCatalog);

impl ToolRouteCallTypes for ToolRoutes {
    fn call_types_for_route(&self, route: &str) -> Vec<String> {
        match self.0.call_types_for(route) {
            Ok(Some(types)) => types.iter().copied().filter_map(call_type_name).collect(),
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "invalid tool request route");
                Vec::new()
            }
        }
    }
}

pub struct AuthToolNames {
    extractors: ToolNameExtractors,
}

impl AuthToolNames {
    pub fn new() -> Result<Self, GuardrailPortError> {
        let routes = ToolRoutes(RouteCatalog::parse(CATALOG)?);
        Ok(Self {
            extractors: ToolNameExtractors::builtin(Arc::new(routes)),
        })
    }

    fn extract(
        &self,
        route: &str,
        data: &BTreeMap<String, GuardrailValue>,
    ) -> Result<Vec<String>, GuardrailPortError> {
        let request = serde_json::from_value::<JsonObject>(serde_json::to_value(data)?)?;
        Ok(extract_request_tool_names(
            route,
            &request,
            &self.extractors,
        )?)
    }
}

impl RequestToolNames for AuthToolNames {
    fn names(&self, route: &str, request_data: &BTreeMap<String, GuardrailValue>) -> Vec<String> {
        self.extract(route, request_data).unwrap_or_else(|error| {
            tracing::warn!(%error, "could not extract request tool names");
            Vec::new()
        })
    }
}
