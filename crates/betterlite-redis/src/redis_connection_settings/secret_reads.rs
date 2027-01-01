mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use super::environment::EnvironmentLookup;
use super::error::RedisSettingsError;

// redis.Redis.__init__ of redis-py 8.1.0 without self, connection_pool, retry and credential_provider, then the names _get_redis_kwargs adds
pub const ENVIRONMENT_KWARGS: [&str; 60] = [
    "host",
    "port",
    "db",
    "password",
    "socket_timeout",
    "socket_connect_timeout",
    "socket_read_size",
    "socket_keepalive",
    "socket_keepalive_options",
    "unix_socket_path",
    "encoding",
    "encoding_errors",
    "decode_responses",
    "retry_on_timeout",
    "retry_on_error",
    "ssl",
    "ssl_keyfile",
    "ssl_certfile",
    "ssl_cert_reqs",
    "ssl_include_verify_flags",
    "ssl_exclude_verify_flags",
    "ssl_ca_certs",
    "ssl_ca_path",
    "ssl_ca_data",
    "ssl_check_hostname",
    "ssl_password",
    "ssl_validate_ocsp",
    "ssl_validate_ocsp_stapled",
    "ssl_ocsp_context",
    "ssl_ocsp_expected_cert",
    "ssl_min_version",
    "ssl_ciphers",
    "max_connections",
    "single_connection_client",
    "health_check_interval",
    "client_name",
    "lib_name",
    "lib_version",
    "driver_info",
    "username",
    "redis_connect_func",
    "protocol",
    "legacy_responses",
    "cache",
    "cache_config",
    "event_dispatcher",
    "maint_notifications_config",
    "oss_cluster_maint_notifications_handler",
    "url",
    "gcp_service_account",
    "gcp_ssl_ca_certs",
    "azure_redis_ad_token",
    "azure_client_id",
    "azure_tenant_id",
    "azure_client_secret",
    "aws_iam_auth",
    "aws_iam_user_name",
    "aws_iam_cache_name",
    "aws_iam_region",
    "aws_iam_serverless",
];

// a replay pass sees the names already read and stops at the first one that was not, so the manager is asked only for what the sync resolve reaches
pub struct ReadProbe<'reads> {
    copy: &'reads BTreeMap<String, String>,
    read: &'reads BTreeSet<String>,
    unread: Mutex<Option<String>>,
}

impl EnvironmentLookup for ReadProbe<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        if self.read.contains(name) {
            return self.copy.get(name).cloned();
        }
        let mut unread = self.unread.lock().unwrap_or_else(PoisonError::into_inner);
        if unread.is_none() {
            *unread = Some(name.to_owned());
        }
        None
    }
}

// _get_redis_client_logic reads its REDIS_* names through get_secret; the copy carries those answers to the sync resolve
pub async fn read_through_manager<T, F>(
    secrets: &LiveSecrets,
    run: F,
) -> Result<(BTreeMap<String, String>, T), RedisSettingsError>
where
    T: Send,
    F: Fn(&ReadProbe<'_>) -> T + Send + Sync,
{
    let mut copy = secrets.environment.lock().await.clone();
    let mut read = BTreeSet::new();
    for kwarg in ENVIRONMENT_KWARGS {
        let name = format!("REDIS_{}", kwarg.to_uppercase());
        read_into(secrets, &mut copy, &mut read, name).await?;
    }
    loop {
        let name = match replay(&copy, &read, &run) {
            (outcome, None) => return Ok((copy, outcome)),
            (_replayed, Some(name)) => name,
        };
        read_into(secrets, &mut copy, &mut read, name).await?;
    }
}

fn replay<T, F>(
    copy: &BTreeMap<String, String>,
    read: &BTreeSet<String>,
    run: &F,
) -> (T, Option<String>)
where
    F: Fn(&ReadProbe<'_>) -> T,
{
    let probe = ReadProbe {
        copy,
        read,
        unread: Mutex::new(None),
    };
    let outcome = run(&probe);
    let unread = probe
        .unread
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    (outcome, unread)
}

// A successful miss clears the old value. The lookup already handles the environment fallback on a dispatch error.
async fn read_into(
    secrets: &LiveSecrets,
    copy: &mut BTreeMap<String, String>,
    read: &mut BTreeSet<String>,
    name: String,
) -> Result<(), RedisSettingsError> {
    let snapshot = secrets.environment.lock().await.clone();
    let answer = match secrets.lookup.get_secret(&snapshot, &name, None).await {
        Ok(answer) => answer,
        Err(source) => return Err(RedisSettingsError::SecretRead { name, source }),
    };
    match answer {
        Some(SecretValue::Text(text)) => {
            copy.insert(name.clone(), text.expose_secret().to_owned());
        }
        Some(SecretValue::Bool(flag)) => {
            copy.insert(name.clone(), flag.to_string());
        }
        None => {
            copy.remove(&name);
        }
    }
    read.insert(name);
    Ok(())
}
