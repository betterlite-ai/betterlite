use std::collections::BTreeMap;
use std::str::FromStr;

use betterlite_env::EnvError;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_factories::RedisClient;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::pubsub::cluster_node_connection;
use betterlite_redis::redis_connection_settings::coercion::coerce_number;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_redis::redis_connection_settings::model::nodes::{ClusterNodeInput, NodeInput as _};
use betterlite_redis::redis_connection_settings::model::scalars::PassthroughValue;
use betterlite_redis::redis_connection_settings::model::settings::RedisConnectionSettings;
use betterlite_redis::redis_live_client::{LiveAsyncClient, LiveClientError, LiveClientFactory};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use percent_encoding::percent_decode_str;
use redis::cluster_routing::{
    MultiSlotArgPattern, MultipleNodeRoutingInfo, Route, RoutingInfo, SlotAddr,
};
use redis::{
    ConnectionAddr, ConnectionInfo, ErrorKind, IntoConnectionInfo as _, RedisError, Value,
    cluster::NodeAddress, cmd, from_redis_value, parse_redis_url,
};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::REDIS_CLUSTER_NODES;
use crate::coord_redis_boot::env_refs::redis_text;
use crate::coord_redis_boot::error::CoordRedisError;

pub(in crate::coord_redis_boot) async fn recheck_cluster(
    settings: &mut RedisConnectionSettings,
    secrets: &LiveSecrets,
) -> Result<(), CoordRedisError> {
    let Some(nodes) = &mut settings.startup_nodes else {
        return configure_url(settings);
    };
    if let Some(text) = redis_text(secrets, REDIS_CLUSTER_NODES).await? {
        let replacement = serde_json::from_str::<Vec<ClusterNodeInput>>(&text)
            .map_err(|source| RedisSettingsError::InvalidClusterNodesJson { source })?;
        nodes.clear();
        for input in replacement {
            let port = coerce_number("REDIS_PORT", Some(input.port))?
                .ok_or(CoordRedisError::MissingTarget)?;
            nodes.push(ClusterNodeInput::from_parts(input.host, port));
        }
    }
    let Some(mut url) = settings.url.take() else {
        nodes.first().ok_or(CoordRedisError::MissingTarget)?;
        return Ok(());
    };
    let info = parse_url(settings, &mut url)?;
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

pub(super) fn configure_url(settings: &mut RedisConnectionSettings) -> Result<(), CoordRedisError> {
    if let Some(mut url) = settings.url.take() {
        parse_url(settings, &mut url)?;
        settings.url = Some(url);
    }
    Ok(())
}

fn parse_url(
    settings: &mut RedisConnectionSettings,
    url: &mut SecretString,
) -> Result<ConnectionInfo, CoordRedisError> {
    let mut parsed = parse_redis_url(url.expose_secret()).ok_or(CoordRedisError::MissingTarget)?;
    let mut query = BTreeMap::new();
    for (name, value) in parsed.query_pairs().into_owned() {
        if !value.is_empty() {
            query.entry(name).or_insert(value);
        }
    }
    for (name, value) in &query {
        query_option(settings, name, value)?;
    }
    match parsed.scheme() {
        "redis" | "rediss" => tcp_url(&mut parsed, &query, settings)?,
        "unix" => {
            if let Some(password) = query.remove("password") {
                query.insert("pass".to_owned(), password);
            }
        }
        _ => return Err(CoordRedisError::MissingTarget),
    }
    parsed.set_query(None);
    if !query.is_empty() {
        parsed.query_pairs_mut().extend_pairs(query);
    }
    *url = SecretString::from(parsed.as_str());
    let info = parsed
        .into_connection_info()
        .map_err(LiveClientError::from)
        .map_err(RedisCacheError::from)?;
    if let Some(name) = info.redis_settings().username() {
        settings.username = Some(name.to_owned());
    }
    Ok(info)
}

fn tcp_url(
    url: &mut Url,
    query: &BTreeMap<String, String>,
    settings: &RedisConnectionSettings,
) -> Result<(), CoordRedisError> {
    let invalid = || CoordRedisError::MissingTarget;
    if url.host().is_none() {
        url.set_host(query.get("host").map(String::as_str))
            .map_err(|_error| invalid())?;
    }
    if url.port().is_none()
        && let Some(port) = query.get("port")
    {
        url.set_port(Some(number("port", port)?))
            .map_err(|()| invalid())?;
    }
    let path = percent_decode_str(url.path())
        .decode_utf8_lossy()
        .replace('/', "");
    let db = match query.get("db") {
        Some(value) => number::<i64>("db", value)?,
        None => path.trim().parse().unwrap_or_default(),
    };
    url.set_path(&db.to_string());
    if url.password().is_none()
        && let Some(password) = &settings.password
    {
        let encoded = password.expose_secret().replace('%', "%25");
        url.set_password(Some(&encoded)).map_err(|()| invalid())?;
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
    let flag = || betterlite_env::flag(key, url_switch(value));
    let mut carry = |option| {
        settings.passthrough.insert(key.to_owned(), option);
    };
    let text = || PassthroughValue::Text(value.to_owned());
    match key {
        "username" => settings.username = Some(value.to_owned()),
        "password" => settings.password = Some(SecretString::from(value)),
        "socket_timeout" => settings.socket_timeout = Some(number(key, value)?),
        "socket_connect_timeout" => settings.socket_connect_timeout = Some(number(key, value)?),
        "socket_keepalive" => settings.socket_keepalive = flag()?,
        "max_connections" => settings.max_connections = Some(number(key, value)?),
        "health_check_interval" => settings.health_check_interval = Some(number(key, value)?),
        "ssl_check_hostname" => carry(PassthroughValue::Bool(flag()?.unwrap_or(true))),
        "ssl_cert_reqs" | "ssl_ca_certs" | "ssl_keyfile" | "ssl_certfile" => carry(text()),
        "socket_read_size" | "ssl_min_version" => {
            let parsed = number::<i64>(key, value)?;
            carry(PassthroughValue::Number(serde_json::Number::from(parsed)));
        }
        "protocol" => {
            number::<i64>(key, value)?;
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

// Keep the discovered slot map for commands. Probe a primary separately so a stalled INFO or PING cannot block it.
pub(super) async fn discover(
    factory: &LiveClientFactory,
    record: RedisClient,
) -> Result<(RedisClient, Option<LiveAsyncClient>), CoordRedisError> {
    let RedisClient::Cluster(group) = &record else {
        return Ok((record, None));
    };
    let connection = factory.open_async(&record, None).await;
    let mut opened =
        connection.map_err(|source| RedisCacheError::from(ClientReuseError::Live(source)))?;
    let LiveAsyncClient::Cluster(conn) = &mut opened else {
        return Err(CoordRedisError::MissingTarget);
    };
    // A single-slot fanout returns the primary address together with COMMAND's server reply.
    let first = vec![(Route::new(0, SlotAddr::Master), Vec::new())];
    let route = MultipleNodeRoutingInfo::MultiSlot((first, MultiSlotArgPattern::KeysOnly));
    let query = |nodes| RoutingInfo::MultiNode((nodes, None));
    let failure = |source| RedisCacheError::from(LiveClientError::Redis(source));
    let primary = conn.route_command(cmd("COMMAND"), query(route));
    let replies = match primary.await.and_then(Value::extract_error) {
        // Partial maps are supported even if slot zero is absent.
        Err(error) if error.kind() == ErrorKind::ClusterConnectionNotFound => conn
            .route_command(cmd("COMMAND"), query(MultipleNodeRoutingInfo::AllMasters))
            .await
            .and_then(Value::extract_error),
        result => result,
    }
    .map_err(failure)?;
    let owners = from_redis_value::<BTreeMap<String, Value>>(replies)
        .map_err(|source| failure(RedisError::from(source)))?;
    let address = owners.keys().next().ok_or(CoordRedisError::MissingTarget)?;
    let node = NodeAddress::try_from(address.as_str()).map_err(failure)?;
    let mut probe = cluster_node_connection(group).map_err(RedisCacheError::from)?;
    probe.host = Some(node.host().to_owned());
    probe.port = Some(i64::from(node.port()));
    Ok((RedisClient::Direct(probe), Some(opened)))
}

fn url_switch(value: &str) -> &str {
    match value {
        "N" | "n" | "F" | "f" => "0",
        "Y" | "y" | "T" | "t" => "1",
        _ => value,
    }
}
