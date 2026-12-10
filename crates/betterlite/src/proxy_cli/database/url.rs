use std::collections::BTreeMap;

use betterlite_config::sections::database_urls::Settings as DatabaseSettings;
use betterlite_config::sections::database_urls::policy::QueryTarget;
use betterlite_db::database_tls::translation::translate_libpq_ssl_params as translate_ssl;
use betterlite_db::database_url_policy::policy::{
    unsupported_db_scheme, unsupported_db_scheme_message,
};
use betterlite_db::database_url_policy::query::{
    AppendQueryParam, QueryValue, add_missing_query_params as add_missing,
    append_query_params as append, url_query_value, with_query_value,
};

use super::failure;
use crate::proxy_cli::deps::Ports;
use crate::proxy_cli::error::RunError;
use crate::proxy_cli::style::{RED, write_line};

pub(super) fn existing(environment: &BTreeMap<String, String>, name: &str) -> Option<String> {
    environment
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
}

pub(super) fn check_schemes(
    environment: &BTreeMap<String, String>,
    ports: &Ports<'_>,
) -> Result<(), RunError> {
    for name in ["DATABASE_URL", "DIRECT_URL"] {
        let Some(url) = existing(environment, name) else {
            continue;
        };
        let Some(scheme) = unsupported_db_scheme(&url).map_err(failure)? else {
            continue;
        };
        let message = unsupported_db_scheme_message(name, &scheme);
        write_line(&mut ports.io.stderr.clone(), RED, &message, environment)?;
        return Err(RunError::Reported { exit_code: 1 });
    }
    Ok(())
}

pub(super) fn rewrite_urls(
    settings: &DatabaseSettings,
    environment: &mut BTreeMap<String, String>,
) -> Result<(), RunError> {
    let connection = settings.writer_connection_params();
    let lifetime = settings.cli_idle_lifetime_params();
    rewrite_writer(settings, environment, &connection, &lifetime)?;
    rewrite_direct(environment, &connection, &lifetime)?;
    rewrite_reader(settings, environment, &lifetime)?;
    Ok(())
}

fn rewrite_writer(
    settings: &DatabaseSettings,
    environment: &mut BTreeMap<String, String>,
    connection: &[(String, AppendQueryParam)],
    lifetime: &[(String, QueryValue)],
) -> Result<(), RunError> {
    let Some(url) = existing(environment, "DATABASE_URL") else {
        return Ok(());
    };
    let base = with_options(settings, QueryTarget::Writer, &url)?;
    let appended = append(Some(base.as_str()), connection)
        .map_err(failure)?
        .url;
    let added = add_missing(&appended, lifetime).map_err(failure)?;
    environment.insert("DATABASE_URL".to_owned(), translated(&added)?);
    Ok(())
}

fn rewrite_direct(
    environment: &mut BTreeMap<String, String>,
    connection: &[(String, AppendQueryParam)],
    lifetime: &[(String, QueryValue)],
) -> Result<(), RunError> {
    let Some(url) = existing(environment, "DIRECT_URL") else {
        return Ok(());
    };
    let appended = append(Some(url.as_str()), connection).map_err(failure)?.url;
    let added = add_missing(&appended, lifetime).map_err(failure)?;
    environment.insert("DIRECT_URL".to_owned(), translated(&added)?);
    Ok(())
}

fn rewrite_reader(
    settings: &DatabaseSettings,
    environment: &mut BTreeMap<String, String>,
    lifetime: &[(String, QueryValue)],
) -> Result<(), RunError> {
    let Some(url) = existing(environment, "DATABASE_URL_READ_REPLICA") else {
        return Ok(());
    };
    let base = with_options(settings, QueryTarget::Reader, &url)?;
    let shared = reader_values(&settings.reader_connection_params());
    let pool_added = add_missing(&base, &shared).map_err(failure)?;
    let lifetime_added = add_missing(&pool_added, lifetime).map_err(failure)?;
    environment.insert(
        "DATABASE_URL_READ_REPLICA".to_owned(),
        translated(&lifetime_added)?,
    );
    Ok(())
}

fn with_options(
    settings: &DatabaseSettings,
    target: QueryTarget,
    url: &str,
) -> Result<String, RunError> {
    let current = url_query_value(Some(url), "options").map_err(failure)?;
    let options = settings.options_for(target, &current).map_err(failure)?;
    if options.is_empty() {
        return Ok(url.to_owned());
    }
    with_query_value(url, "options", &options).map_err(failure)
}

// B4176's params carry lists, and a list under an allowlisted key is left to the URL rather than rendered
fn reader_values(params: &[(String, AppendQueryParam)]) -> Vec<(String, QueryValue)> {
    params
        .iter()
        .filter_map(|(name, value)| match value {
            AppendQueryParam::Bool(flag) => Some((
                name.clone(),
                QueryValue::Text(if *flag { "True" } else { "False" }.to_owned()),
            )),
            AppendQueryParam::Scalar(scalar) => Some((name.clone(), scalar.clone())),
            AppendQueryParam::List(_) => None,
        })
        .collect()
}

fn translated(url: &str) -> Result<String, RunError> {
    translate_ssl(url, |path, _host, _port| path.to_owned()).map_err(failure)
}
