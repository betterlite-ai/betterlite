use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;
use url::Url;

use crate::zerobus::client::init_params::ZerobusInitParams;
use crate::zerobus::client::types::ZerobusConnection;

pub const ENV_REFERENCE_PREFIX: &str = "os.environ/";
pub const SERVER_ENDPOINT: &str = "ZEROBUS_SERVER_ENDPOINT";
pub const WORKSPACE_URL: &str = "ZEROBUS_WORKSPACE_URL";
pub const CLIENT_ID: &str = "ZEROBUS_CLIENT_ID";
pub const CLIENT_SECRET: &str = "ZEROBUS_CLIENT_SECRET";
pub const TABLE_NAME: &str = "ZEROBUS_TABLE_NAME";

const VARIABLE_PREFIX: &str = "ZEROBUS_";

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error(
        "zerobus logging requires {variable}. Set it in the environment, or callback_settings.zerobus.{key} in config.yaml"
    )]
    Missing { variable: String, key: String },
    #[error(
        "ZEROBUS_SERVER_ENDPOINT {endpoint:?} does not look like https://<workspace_id>.zerobus.<region>.cloud.databricks.com"
    )]
    WorkspaceId { endpoint: String },
    #[error("ZEROBUS_TABLE_NAME {table_name:?} must be fully qualified as catalog.schema.table")]
    TableName { table_name: String },
    #[error(
        "zerobus reads its connection settings when it starts, which needs a multi-thread tokio runtime"
    )]
    Runtime,
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
}

pub async fn connection_for(
    params: &ZerobusInitParams,
    secrets: &LiveSecrets,
) -> Result<ZerobusConnection, ConnectionError> {
    let server_endpoint =
        setting(params.server_endpoint.as_deref(), SERVER_ENDPOINT, secrets).await?;
    let workspace_url = setting(params.workspace_url.as_deref(), WORKSPACE_URL, secrets).await?;
    let workspace_id = workspace_id(server_endpoint.expose_secret())?;
    let client_id = setting(params.client_id.as_deref(), CLIENT_ID, secrets).await?;
    let client_secret = setting(
        params
            .client_secret
            .as_ref()
            .map(ExposeSecret::expose_secret),
        CLIENT_SECRET,
        secrets,
    )
    .await?;
    let table_name = table_name(params.table_name.as_deref(), secrets).await?;
    Ok(ZerobusConnection {
        workspace_url: workspace_url.expose_secret().to_owned(),
        workspace_id,
        server_endpoint: server_endpoint.expose_secret().to_owned(),
        client_id: client_id.expose_secret().to_owned(),
        client_secret,
        table_name,
    })
}

// the ZEROBUS_ name is read only when the configured value is unset, empty or a reference to nothing
pub(super) async fn setting(
    configured: Option<&str>,
    variable: &str,
    secrets: &LiveSecrets,
) -> Result<SecretString, ConnectionError> {
    if let Some(value) = configured.filter(|value| !value.is_empty())
        && let Some(resolved) = resolved_secret(value, secrets).await?
    {
        return Ok(resolved);
    }
    if let Some(value) = secrets.secret_str(variable).await? {
        return Ok(value);
    }
    Err(ConnectionError::Missing {
        variable: variable.to_owned(),
        key: key_for(variable),
    })
}

// only an os.environ/ reference reaches the reader, so a literal secret never becomes a manager read or a logged name
pub(super) async fn resolved_secret(
    value: &str,
    secrets: &LiveSecrets,
) -> Result<Option<SecretString>, SecretLookupError> {
    if value.starts_with(ENV_REFERENCE_PREFIX) {
        return secrets.secret_str(value).await;
    }
    Ok(Some(SecretString::from(value)))
}

fn key_for(variable: &str) -> String {
    variable
        .strip_prefix(VARIABLE_PREFIX)
        .unwrap_or(variable)
        .to_ascii_lowercase()
}

pub(super) fn workspace_id(server_endpoint: &str) -> Result<String, ConnectionError> {
    let host = Url::parse(server_endpoint)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let label = host.split('.').next().unwrap_or_default();
    if label.is_empty() || !label.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ConnectionError::WorkspaceId {
            endpoint: server_endpoint.to_owned(),
        });
    }
    Ok(label.to_owned())
}

async fn table_name(
    configured: Option<&str>,
    secrets: &LiveSecrets,
) -> Result<String, ConnectionError> {
    let table_name = setting(configured, TABLE_NAME, secrets)
        .await?
        .expose_secret()
        .to_owned();
    if table_name.matches('.').count() != 2 {
        return Err(ConnectionError::TableName { table_name });
    }
    Ok(table_name)
}
