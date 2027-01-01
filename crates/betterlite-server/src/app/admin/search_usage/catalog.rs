use std::str::FromStr as _;

use betterlite_core::api::search_providers::registry::names::SearchProviderName;
use betterlite_server_mcp::search_tool_routes::state::{PortError, ProviderCatalog};

// get_provider_search_config(provider).ui_friendly_name(): the names that map to a config are the ones it knows
pub(super) struct ProviderNames;

impl ProviderCatalog for ProviderNames {
    fn ui_friendly_name(&self, provider: &str) -> Result<Option<String>, PortError> {
        let name = SearchProviderName::from_str(provider).ok();
        Ok(name.map(|found| found.display_name().to_owned()))
    }
}
