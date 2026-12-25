use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const BUDGET_CHECK: &str = "router_budget_limiting";
const PROMPT_CACHING_CHECK: &str = "prompt_caching";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    router_settings: Router,
}

#[derive(Debug, Default, Deserialize)]
struct Router {
    optional_pre_call_checks: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    // add_optional_pre_call_checks registers the checks in list order, so a budget listed ahead of prompt_caching filters first
    pub before_prompt_caching: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let names = self
            .router_settings
            .optional_pre_call_checks
            .into_iter()
            .flatten()
            .map(|check| resolve_string(check, "router_settings.optional_pre_call_checks", lookup))
            .collect::<Result<Vec<_>, _>>()?;
        let budget = names.iter().position(|name| name == BUDGET_CHECK);
        let prompt_caching = names.iter().position(|name| name == PROMPT_CACHING_CHECK);
        Ok(Settings {
            enabled: budget.is_some(),
            before_prompt_caching: budget
                .zip(prompt_caching)
                .is_some_and(|(first, second)| first < second),
        })
    }
}
