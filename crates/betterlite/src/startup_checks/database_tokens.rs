use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::database_tokens::urls::apply_writer_url_to_env;
use betterlite_server_ops::database_startup::tokens::production_token_providers;
use secrecy::ExposeSecret as _;
use tokio::runtime::Handle;

use crate::proxy_cli::deps::ports::{PortError, TokenAuthApplier};

mod tests;

pub struct EnvironmentTokens;

impl TokenAuthApplier for EnvironmentTokens {
    fn apply(
        &self,
        environment: &mut BTreeMap<String, String>,
        toggles: TokenToggles,
    ) -> Result<(), PortError> {
        let runtime = Handle::current();
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load("")
        .map_err(|source| PortError {
            message: source.to_string(),
        })?;
        let providers =
            production_token_providers(&config, environment, runtime).map_err(|source| {
                PortError {
                    message: source.to_string(),
                }
            })?;
        let result = apply_writer_url_to_env(
            &config.sections.database_urls.endpoints,
            toggles,
            config.sections.database_tokens.pooled_database_url,
            &providers,
        )
        .map_err(|source| PortError {
            message: source.to_string(),
        })?;
        let updates = result.updates;
        for update in updates {
            environment.insert(update.name, update.value.expose_secret().to_owned());
        }
        Ok(())
    }
}
