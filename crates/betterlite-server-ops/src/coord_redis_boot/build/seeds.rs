use std::collections::{BTreeMap, BTreeSet};

use betterlite_env::number;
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
use redis::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo};
use redis::{
    ConnectionAddr, ConnectionInfo, IntoConnectionInfo as _, RedisError, cluster::NodeAddress, cmd,
    from_redis_value, parse_redis_url,
};
use secrecy::{ExposeSecret as _, SecretString};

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
    if !matches!(parsed.scheme(), "redis" | "rediss" | "unix" | "redis+unix") {
        return Err(CoordRedisError::MissingTarget);
    }
    // redis-py uses the first nonempty value of each parameter, and db takes priority over the path.
    let mut seen = BTreeSet::new();
    let mut db = None;
    for (name, value) in parsed.query_pairs() {
        if value.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        if name == "db" {
            db = number::<i64>("db", &value)?;
        } else {
            query_option(settings, &name, &value)?;
        }
    }
    if matches!(parsed.scheme(), "redis" | "rediss") {
        if let Some(database) = db {
            parsed.set_path(&database.to_string());
        }
        // UrlClient reads TCP credentials from userinfo. Escape literal percent signs before redis-rs decodes them.
        if parsed.password().is_none()
            && let Some(password) = &settings.password
        {
            let encoded = password.expose_secret().replace('%', "%25");
            parsed
                .set_password(Some(&encoded))
                .map_err(|()| CoordRedisError::MissingTarget)?;
        }
        *url = SecretString::from(parsed.as_str());
    }
    let info = parsed
        .into_connection_info()
        .map_err(LiveClientError::from)
        .map_err(RedisCacheError::from)?;
    if let Some(name) = info.redis_settings().username() {
        settings.username = Some(name.to_owned());
    }
    Ok(info)
}

fn query_option(
    settings: &mut RedisConnectionSettings,
    key: &str,
    value: &str,
) -> Result<(), CoordRedisError> {
    let flag = || {
        !matches!(
            value.to_ascii_uppercase().as_str(),
            "0" | "F" | "FALSE" | "N" | "NO"
        )
    };
    let mut carry = |option| {
        settings.passthrough.insert(key.to_owned(), option);
    };
    let text = || PassthroughValue::Text(value.to_owned());
    match key {
        "username" => settings.username = Some(value.to_owned()),
        "password" => settings.password = Some(SecretString::from(value)),
        "socket_timeout" => settings.socket_timeout = number(key, value)?,
        "socket_connect_timeout" => settings.socket_connect_timeout = number(key, value)?,
        "socket_keepalive" => settings.socket_keepalive = Some(flag()),
        "max_connections" => settings.max_connections = number(key, value)?,
        "health_check_interval" => settings.health_check_interval = number(key, value)?,
        "ssl_check_hostname" => carry(PassthroughValue::Bool(flag())),
        "ssl_cert_reqs" | "ssl_ca_certs" | "ssl_keyfile" | "ssl_certfile" => carry(text()),
        "socket_read_size" | "ssl_min_version" => {
            let parsed = number::<i64>(key, value)?.ok_or(CoordRedisError::MissingTarget)?;
            carry(PassthroughValue::Number(serde_json::Number::from(parsed)));
        }
        "protocol" => {
            number::<i64>(key, value)?.ok_or(CoordRedisError::MissingTarget)?;
        }
        "timeout" => {
            number::<f64>(key, value)?.ok_or(CoordRedisError::MissingTarget)?;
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
    let flags = value.replace(['[', ']'], "");
    for flag in flags.split(',') {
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
    let routes = RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None));
    let failure = |source| RedisCacheError::from(LiveClientError::Redis(source));
    let ping = conn.route_command(cmd("PING"), routes);
    let replies = ping.await.map_err(failure)?;
    let owners = from_redis_value::<BTreeMap<String, String>>(replies)
        .map_err(|source| failure(RedisError::from(source)))?;
    let address = owners.keys().next().ok_or(CoordRedisError::MissingTarget)?;
    let node = NodeAddress::try_from(address.as_str()).map_err(failure)?;
    let mut probe = cluster_node_connection(group).map_err(RedisCacheError::from)?;
    probe.host = Some(node.host().to_owned());
    probe.port = Some(i64::from(node.port()));
    Ok((RedisClient::Direct(probe), Some(opened)))
}
