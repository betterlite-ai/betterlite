use std::net::Ipv6Addr;

use betterlite_env::number;
use betterlite_redis::redis_connection_settings::coercion::coerce_number;
use betterlite_redis::redis_connection_settings::model::nodes::{ClusterNodeInput, NodeInput as _};
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use percent_encoding::percent_decode_str;
use redis::{IntoConnectionInfo as _, parse_redis_url};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::{BTreeMap, LiveSecrets, RedisConnectionSettings, RedisSettingsError, redis_text};
use crate::coord_redis_boot::error::CoordRedisError::{self, MissingTarget};

pub(in crate::coord_redis_boot) async fn recheck_cluster(
    settings: &mut RedisConnectionSettings,
    secrets: &LiveSecrets,
) -> Result<(), CoordRedisError> {
    if let Some(nodes) = &mut settings.startup_nodes
        && let Some(text) = redis_text(secrets, super::REDIS_CLUSTER_NODES).await?
    {
        let replacement = serde_json::from_str::<Vec<ClusterNodeInput>>(&text)
            .map_err(|source| RedisSettingsError::InvalidClusterNodesJson { source })?;
        nodes.clear();
        for input in replacement {
            let port = coerce_number("REDIS_PORT", Some(input.port))?.ok_or(MissingTarget)?;
            nodes.push(ClusterNodeInput::from_parts(input.host, port));
        }
    }
    if settings.url.is_none() && settings.startup_nodes.as_ref().is_some_and(Vec::is_empty) {
        return Err(MissingTarget);
    }
    configure_url(settings)
}

pub(super) fn configure_url(settings: &mut RedisConnectionSettings) -> Result<(), CoordRedisError> {
    let Some(url) = settings.url.take() else {
        return Ok(());
    };
    let raw = url.expose_secret();
    let endpoint = parse_redis_url(raw);
    let absent = endpoint.is_none();
    let mut parsed = endpoint
        .or_else(|| hostless_url(raw))
        .ok_or(MissingTarget)?;
    let mut query = BTreeMap::new();
    for (name, mut value) in parsed.query_pairs().into_owned() {
        if !value.is_empty() && !query.contains_key(&name) {
            query_option(settings, &name, &mut value)?;
            query.insert(name, value);
        }
    }
    let decode = |value: &str| percent_decode_str(value).decode_utf8_lossy().into_owned();
    if !parsed.username().is_empty() {
        settings.username = Some(decode(parsed.username()));
    }
    if let Some(pass) = parsed.password() {
        settings.password = Some(SecretString::from(decode(pass)));
    }
    let standalone = settings.startup_nodes.is_none();
    match parsed.scheme() {
        "redis" | "rediss" => tcp_url(&mut parsed, &query, settings, absent)?,
        "unix" if standalone => {
            let password = settings.password.as_ref().map(ExposeSecret::expose_secret);
            if password.is_some() || settings.username.is_some() {
                query.insert("pass".to_owned(), password.unwrap_or_default().to_owned());
            }
        }
        _ => return Err(MissingTarget),
    }
    parsed.query_pairs_mut().clear().extend_pairs(query);
    let uri = parsed.as_str();
    uri.into_connection_info().map_err(|_error| MissingTarget)?;
    settings.url = standalone.then(|| SecretString::from(uri));
    Ok(())
}

fn hostless_url(raw: &str) -> Option<Url> {
    let (prefix, tail) = raw.split_once("://")?;
    let scheme = prefix.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "redis" | "rediss") {
        return None;
    }
    let authority = tail.split(['/', '?', '#']).next()?;
    let suffix = tail.strip_prefix(authority)?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, address)| address);
    if !host_port.is_empty() && !host_port.starts_with(':') {
        return None;
    }
    let userinfo = authority.strip_suffix(host_port)?;
    parse_redis_url(&format!(
        "{scheme}://{userinfo}localhost{host_port}{suffix}"
    ))
}

fn tcp_url(
    url: &mut Url,
    query: &BTreeMap<String, String>,
    settings: &mut RedisConnectionSettings,
    absent: bool,
) -> Result<(), CoordRedisError> {
    let fallback = query.get("host").map_or("localhost", String::as_str);
    let host = match url.host_str().filter(|_host| !absent) {
        Some(name) => percent_decode_str(name).decode_utf8_lossy().into_owned(),
        None => fallback.to_owned(),
    };
    let ipv6 = host.parse::<Ipv6Addr>();
    let address = ipv6.map_or(host, |ip| format!("[{ip}]"));
    url.set_host(Some(&address))
        .map_err(|_error| MissingTarget)?;
    if let (None, Some(port)) = (url.port(), query.get("port")) {
        url.set_port(Some(number("port", port)?.ok_or(MissingTarget)?))
            .map_err(|()| MissingTarget)?;
    }
    let path = percent_decode_str(url.path()).decode_utf8_lossy();
    let db = match query.get("db") {
        Some(value) => number::<i64>("db", value)?.ok_or(MissingTarget)?,
        None => path.replace('/', "").trim().parse().unwrap_or_default(),
    };
    url.set_path(&db.to_string());
    if let Some(nodes) = &mut settings.startup_nodes {
        if db != 0 {
            return Err(MissingTarget);
        }
        if url.scheme() == "rediss" {
            settings.ssl = Some(true);
        }
        if let Some(protocol) = query.get("protocol") {
            let version = PassthroughValue::Text(protocol.clone());
            settings.passthrough.insert("url_resp".to_owned(), version);
        }
        let server = address.trim_matches(['[', ']']).to_owned();
        let port = i64::from(url.port().unwrap_or(6379));
        nodes.push(ClusterNodeInput::from_parts(server, port));
    }
    if let (None, Some(password)) = (url.password(), &settings.password) {
        let encoded = password.expose_secret().replace('%', "%25");
        url.set_password(Some(&encoded))
            .map_err(|()| MissingTarget)?;
    }
    Ok(())
}

const VERIFY_FLAGS: [&str; 7] = [
    "VERIFY_DEFAULT",
    "VERIFY_CRL_CHECK_LEAF",
    "VERIFY_CRL_CHECK_CHAIN",
    "VERIFY_X509_STRICT",
    "VERIFY_ALLOW_PROXY_CERTS",
    "VERIFY_X509_TRUSTED_FIRST",
    "VERIFY_X509_PARTIAL_CHAIN",
];

fn query_option(
    settings: &mut RedisConnectionSettings,
    key: &str,
    value: &mut String,
) -> Result<(), CoordRedisError> {
    // Redis URL flags have their own vocabulary. In particular, off must keep hostname checks enabled.
    let upper = value.to_ascii_uppercase();
    let enabled = !matches!(upper.as_str(), "0" | "N" | "F" | "NO" | "FALSE");
    let mut carry = |option| {
        settings.passthrough.insert(key.to_owned(), option);
    };
    let text = || PassthroughValue::Text(value.to_owned());
    let integer = || number::<i64>(key, value)?.ok_or(MissingTarget);
    let seconds = || number::<f64>(key, value)?.ok_or(MissingTarget);
    match key {
        "protocol" => *value = integer()?.to_string(),
        "username" => settings.username = Some(value.to_owned()),
        "password" => settings.password = Some(SecretString::from(value.as_str())),
        "socket_timeout" => settings.socket_timeout = Some(seconds()?),
        "socket_connect_timeout" => settings.socket_connect_timeout = Some(seconds()?),
        "socket_keepalive" => settings.socket_keepalive = Some(enabled),
        "max_connections" => settings.max_connections = Some(integer()?),
        "health_check_interval" => settings.health_check_interval = Some(integer()?),
        "ssl_check_hostname" => carry(PassthroughValue::Bool(enabled)),
        "ssl_cert_reqs" | "ssl_ca_certs" | "ssl_keyfile" | "ssl_certfile" => carry(text()),
        "socket_read_size" | "ssl_min_version" => {
            let parsed = integer()?;
            carry(PassthroughValue::Number(serde_json::Number::from(parsed)));
        }
        "timeout" => {
            seconds()?;
            carry(text());
        }
        "ssl_include_verify_flags" | "ssl_exclude_verify_flags" => {
            for flag in value.replace(['[', ']'], "").split(',') {
                if !VERIFY_FLAGS.contains(&flag.trim()) {
                    return Err(MissingTarget);
                }
            }
            carry(text());
        }
        _ => {}
    }
    Ok(())
}
