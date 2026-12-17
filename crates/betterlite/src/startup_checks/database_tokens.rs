use std::collections::BTreeMap;
use std::error::Error;

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::database_tokens::urls::apply_writer_url_to_env;
use betterlite_db::database_urls::update::ConfigurationUpdate;
use betterlite_server_ops::database_startup::tokens::{
    ProductionTokenError, production_token_providers,
};
use secrecy::ExposeSecret as _;
use tokio::runtime::Handle;

use crate::proxy_cli::deps::ports::{PortError, TokenAuthApplier};

mod tests;

pub struct EnvironmentTokens;

#[derive(Debug, thiserror::Error)]
enum TokenApplyError {
    #[error("the configuration could not be loaded")]
    Config(#[from] ConfigError),
    #[error("the database token providers could not be built")]
    Providers(#[from] ProductionTokenError),
    #[error("the writer URL could not be built")]
    Url(#[source] Box<dyn Error + Send + Sync>),
}

// PortError carries text only, so its message joins every cause the typed error holds
impl From<TokenApplyError> for PortError {
    fn from(error: TokenApplyError) -> Self {
        let mut message = error.to_string();
        let mut cause = error.source();
        while let Some(inner) = cause {
            message.push_str(": ");
            message.push_str(&inner.to_string());
            cause = inner.source();
        }
        Self { message }
    }
}

fn minted_updates(
    environment: &BTreeMap<String, String>,
    toggles: TokenToggles,
) -> Result<Vec<ConfigurationUpdate>, TokenApplyError> {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")?;
    let providers = production_token_providers(&config, environment, Handle::current())?;
    let result = apply_writer_url_to_env(
        &config.sections.database_urls.endpoints,
        toggles,
        config.sections.database_tokens.pooled_database_url,
        &providers,
    )
    .map_err(|source| TokenApplyError::Url(Box::new(source)))?;
    Ok(result.updates)
}

impl TokenAuthApplier for EnvironmentTokens {
    fn apply(
        &self,
        environment: &mut BTreeMap<String, String>,
        toggles: TokenToggles,
    ) -> Result<(), PortError> {
        let updates = minted_updates(environment, toggles)?;
        for update in updates {
            environment.insert(update.name, update.value.expose_secret().to_owned());
        }
        Ok(())
    }
}
