use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;

use super::ports::{SamplingBudgetCheck, SamplingEntities, SamplingPipeline};

// what the handler reads off the running proxy, borrowed once per request
pub struct SamplingWiring<'proxy> {
    pub catalog: SamplingCatalog<'proxy>,
    pub access: SamplingAccess<'proxy>,
    pub budget: &'proxy dyn SamplingBudgetCheck,
    pub pipeline: &'proxy dyn SamplingPipeline,
    pub route_registry: &'proxy PassThroughRegistry,
    pub route_exclusions: &'proxy [String],
}

// llm_router.get_model_names() or litellm.model_list, the model catalog behind them and the two configured defaults
pub struct SamplingCatalog<'names> {
    pub router_model_names: &'names [String],
    pub model_list_names: &'names [String],
    pub model_info: &'names BTreeMap<String, ModelInfo>,
    pub default_model: Option<&'names str>,
    pub fallback_sampling_model: Option<&'names str>,
}

pub struct SamplingAccess<'models> {
    pub context: &'models ModelAccessContext<'models>,
    pub teams: Option<&'models TeamLookup>,
    pub entities: Option<&'models dyn SamplingEntities>,
    pub admission: Option<&'models TeamAdmission<'models>>,
}

// the MCP connection's headers and client address the synthetic request carries
pub struct SamplingContext<'headers> {
    pub raw_headers: Option<&'headers [(String, String)]>,
    pub client_ip: Option<&'headers str>,
}
