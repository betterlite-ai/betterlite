use std::collections::BTreeMap;
use std::net::Ipv6Addr;
use std::str::FromStr;

use betterlite_env::EnvError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_connection_settings::coercion::coerce_number;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::{ClusterNodeInput, NodeInput as _};
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_redis::redis_connection_settings::model::settings::RedisConnectionSettings;
use betterlite_redis::redis_live_client::LiveClientError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use percent_encoding::percent_decode_str;
use redis::{ConnectionAddr, IntoConnectionInfo as _, parse_redis_url};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::REDIS_CLUSTER_NODES;
use crate::coord_redis_boot::env_refs::redis_text;
use crate::coord_redis_boot::error::CoordRedisError;

pub(in crate::coord_redis_boot) async fn recheck_cluster(
    settings: &mut RedisConnectionSettings,
    secrets: &LiveSecrets,
) -> Result<(), CoordRedisError> {
    if let Some(nodes) = &mut settings.startup_nodes
        && let Some(text) = redis_text(secrets, REDIS_CLUSTER_NODES).await?
    {
        let replacement = serde_json::from_str::<Vec<ClusterNodeInput>>(&text)
            .map_err(|source| RedisSettingsError::InvalidClusterNodesJson { source })?;
        nodes.clear();
        for input in replacement {
            let port = coerce_number("REDIS_PORT", Some(input.port))?
                .ok_or(CoordRedisError::MissingTarget)?;
            nodes.push(ClusterNodeInput::from_parts(input.host, port));
        }
    }
    if settings.url.is_none() && settings.startup_nodes.as_ref().is_some_and(Vec::is_empty) {
        return Err(CoordRedisError::MissingTarget);
    }
    configure_url(settings)
}

pub(super) fn configure_url(settings: &mut RedisConnectionSettings) -> Result<(), CoordRedisError> {
    let Some(url) = settings.url.take() else {
        return Ok(());
    };
    let raw = url.expose_secret();
    let mut parsed = parse_redis_url(raw)
        .or_else(|| {
            raw.strip_prefix("unix://")?;
            parse_redis_url(&raw.replacen("@/", "@localhost/", 1))
        })
        .ok_or(CoordRedisError::MissingTarget)?;
    normalize(&mut parsed, settings)?;
    let info = parsed
        .as_str()
        .into_connection_info()
        .map_err(|source| RedisCacheError::from(LiveClientError::Redis(source)))?;
    if settings.startup_nodes.is_none() {
        settings.url = Some(SecretString::from(parsed.as_str()));
        return Ok(());
    }
    let auth = info.redis_settings();
    let (ConnectionAddr::Tcp(host, port) | ConnectionAddr::TcpTls { host, port, .. }) = info.addr()
    else {
        return Err(CoordRedisError::MissingTarget);
    };
    if auth.db() != 0 {
        return Err(CoordRedisError::MissingTarget);
    }
    if matches!(info.addr(), ConnectionAddr::TcpTls { .. }) {
        settings.ssl = Some(true);
    }
    let node = ClusterNodeInput::from_parts(host.clone(), i64::from(*port));
    settings.startup_nodes.get_or_insert_default().push(node);
    if let Some(password) = auth.password() {
        settings.password = Some(SecretString::from(password));
    }
    Ok(())
}

fn normalize(
    parsed: &mut Url,
    settings: &mut RedisConnectionSettings,
) -> Result<(), CoordRedisError> {
    let mut query = BTreeMap::new();
    for (name, value) in parsed.query_pairs().into_owned() {
        if !value.is_empty() {
            query.entry(name).or_insert(value);
        }
    }
    for (name, value) in &query {
        query_option(settings, name, value)?;
    }
    if let Some(protocol) = query.get_mut("protocol") {
        *protocol = number::<i64>("protocol", protocol)?.to_string();
    }
    let decode = |value: &str| percent_decode_str(value).decode_utf8_lossy().into_owned();
    if !parsed.username().is_empty() {
        settings.username = Some(decode(parsed.username()));
    }
    match parsed.scheme() {
        "redis" | "rediss" => tcp_url(parsed, &query, settings)?,
        "unix" => {
            let password = parsed.password().map(decode);
            if let Some(pass) = password.or_else(|| query.remove("password")) {
                query.insert("pass".to_owned(), pass);
            }
        }
        _ => return Err(CoordRedisError::MissingTarget),
    }
    parsed.set_query(None);
    if !query.is_empty() {
        parsed.query_pairs_mut().extend_pairs(query);
    }
    Ok(())
}

fn tcp_url(
    url: &mut Url,
    query: &BTreeMap<String, String>,
    settings: &RedisConnectionSettings,
) -> Result<(), CoordRedisError> {
    let fallback = query.get("host").map_or("localhost", String::as_str);
    let host = url.host_str().map_or_else(
        || fallback.to_owned(),
        |name| percent_decode_str(name).decode_utf8_lossy().into_owned(),
    );
    let address = match host.parse::<Ipv6Addr>() {
        Ok(ip) => format!("[{ip}]"),
        Err(_source) => host,
    };
    url.set_host(Some(&address))
        .map_err(|_error| CoordRedisError::MissingTarget)?;
    if let (None, Some(port)) = (url.port(), query.get("port")) {
        url.set_port(Some(number("port", port)?))
            .map_err(|()| CoordRedisError::MissingTarget)?;
    }
    let path = percent_decode_str(url.path())
        .decode_utf8_lossy()
        .replace('/', "");
    let db = match query.get("db") {
        Some(value) => number::<i64>("db", value)?,
        None => path.trim().parse().unwrap_or_default(),
    };
    url.set_path(&db.to_string());
    if let (None, Some(password)) = (url.password(), &settings.password) {
        let encoded = password.expose_secret().replace('%', "%25");
        url.set_password(Some(&encoded))
            .map_err(|()| CoordRedisError::MissingTarget)?;
    }
    Ok(())
}

fn number<T>(name: &str, value: &str) -> Result<T, EnvError>
where
    T: FromStr,
{
    betterlite_env::number(name, value)?.ok_or_else(|| EnvError::Number {
        name: name.to_owned(),
    })
}

fn query_option(
    settings: &mut RedisConnectionSettings,
    key: &str,
    value: &str,
) -> Result<(), CoordRedisError> {
    // Redis URL flags have their own vocabulary. In particular, off must keep hostname checks enabled.
    let upper = value.to_ascii_uppercase();
    let enabled = !matches!(upper.as_str(), "0" | "N" | "F" | "NO" | "FALSE");
    let mut carry = |option| {
        settings.passthrough.insert(key.to_owned(), option);
    };
    let text = || PassthroughValue::Text(value.to_owned());
    match key {
        "username" => settings.username = Some(value.to_owned()),
        "password" => settings.password = Some(SecretString::from(value)),
        "socket_timeout" => settings.socket_timeout = Some(number(key, value)?),
        "socket_connect_timeout" => settings.socket_connect_timeout = Some(number(key, value)?),
        "socket_keepalive" => settings.socket_keepalive = Some(enabled),
        "max_connections" => settings.max_connections = Some(number(key, value)?),
        "health_check_interval" => settings.health_check_interval = Some(number(key, value)?),
        "ssl_check_hostname" => carry(PassthroughValue::Bool(enabled)),
        "ssl_cert_reqs" | "ssl_ca_certs" | "ssl_keyfile" | "ssl_certfile" => carry(text()),
        "socket_read_size" | "ssl_min_version" => {
            let parsed = number::<i64>(key, value)?;
            carry(PassthroughValue::Number(serde_json::Number::from(parsed)));
        }
        "timeout" => {
            number::<f64>(key, value)?;
            carry(text());
        }
        "ssl_include_verify_flags" | "ssl_exclude_verify_flags" => {
            validate_ssl_flags(value)?;
            carry(text());
        }
        _ => {}
    }
    Ok(())
}

fn validate_ssl_flags(value: &str) -> Result<(), CoordRedisError> {
    for flag in value.replace(['[', ']'], "").split(',') {
        match flag.trim() {
            "VERIFY_DEFAULT"
            | "VERIFY_CRL_CHECK_LEAF"
            | "VERIFY_CRL_CHECK_CHAIN"
            | "VERIFY_X509_STRICT"
            | "VERIFY_ALLOW_PROXY_CERTS"
            | "VERIFY_X509_TRUSTED_FIRST"
            | "VERIFY_X509_PARTIAL_CHAIN" => {}
            _ => return Err(CoordRedisError::MissingTarget),
        }
    }
    Ok(())
}
