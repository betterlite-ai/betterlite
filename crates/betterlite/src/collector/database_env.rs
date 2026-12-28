use std::collections::BTreeMap;

use betterlite_db::database_tls::translation::{TranslateError, translate_libpq_ssl_params};
use betterlite_db::database_url_policy::query::{
    QueryValue, add_missing_query_params, connection_params_from_url,
};
use betterlite_db::database_url_policy::url_codec::UrlSplitError;
use betterlite_db::database_urls::error::DatabaseUrlError;
use betterlite_db::database_urls::scheme::validate_component_schemes;
use betterlite_db::database_urls::settings::idle_lifetime_params;
use secrecy::ExposeSecret as _;
use thiserror::Error;

use super::CollectorBootstrap;

mod tests;

#[derive(Debug, Error)]
pub enum DatabaseEnvError {
    #[error(transparent)]
    Scheme(#[from] DatabaseUrlError),
    #[error(transparent)]
    Url(#[from] UrlSplitError),
    #[error(transparent)]
    Ssl(#[from] TranslateError),
}

// DatabaseURLSettings.apply_to_env, written to the map the proxy startup reads instead of os.environ
pub fn apply(
    bootstrap: &CollectorBootstrap,
    environment: &mut BTreeMap<String, String>,
) -> Result<(), DatabaseEnvError> {
    let settings = &bootstrap.database;
    validate_component_schemes(settings)?;
    if let Some(writer) = &bootstrap.writer_url {
        environment.insert("DATABASE_URL".to_owned(), writer.expose_secret().to_owned());
    }
    let keep_root_cert = |path: &str, _host: &str, _port: u16| path.to_owned();
    let pgbouncer = [("pgbouncer".to_owned(), QueryValue::Text("true".to_owned()))];
    let lifetime = idle_lifetime_params(settings);
    for name in ["DATABASE_URL", "DIRECT_URL"] {
        let Some(url) = environment.get(name).filter(|url| !url.is_empty()) else {
            continue;
        };
        let mut rewritten = translate_libpq_ssl_params(url, keep_root_cert)?;
        if settings.disable_prepared_statements {
            rewritten = add_missing_query_params(&rewritten, &pgbouncer)?;
        }
        let finished = add_missing_query_params(&rewritten, &lifetime)?;
        environment.insert(name.to_owned(), finished);
    }
    let Some(reader) = &bootstrap.reader_url else {
        return Ok(());
    };
    let writer = environment.get("DATABASE_URL").map_or("", String::as_str);
    let shared = connection_params_from_url(writer)?;
    let translated = translate_libpq_ssl_params(reader.expose_secret(), keep_root_cert)?;
    let replica = add_missing_query_params(&translated, &shared)?;
    environment.insert("DATABASE_URL_READ_REPLICA".to_owned(), replica);
    Ok(())
}
