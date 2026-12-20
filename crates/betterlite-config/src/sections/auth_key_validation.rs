mod tests;

use rust_decimal::Decimal;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::auth_model_budgets::Raw as ModelBudgetRaw;

// litellm.__init__ pins max_budget to 0.0, and get_global_proxy_spend reads only above it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub max_budget: Decimal,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_budget: Decimal::ZERO,
        }
    }
}

// delegate directly so serde_ignored still reports unknown keys to the loader
#[derive(Debug, Default, serde::Deserialize)]
#[serde(transparent)]
pub struct Raw {
    settings: ModelBudgetRaw,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let pinned = self.settings.convert(lookup)?;
        Ok(Settings {
            max_budget: pinned.max_budget,
        })
    }
}
