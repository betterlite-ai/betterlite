use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::chain::secret_manager::stored_keys::AwsStoredKeyWriter;
use betterlite_bedrock::credentials::chain::secret_manager::{kms_client, secret_manager_client};
use betterlite_config::sections::key_management_settings::Settings;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::aws::AwsSecretsManager;
use betterlite_secret_managers::aws::client_init::AwsKeyManagementSettings;
use betterlite_secret_managers::aws_kms::initialization::validate_environment as validate_aws_kms;
use betterlite_secret_managers::cyberark::{Clock, CyberArkSecretManager};
use betterlite_secret_managers::google_kms::initialization::validate_environment as validate_google_kms;
use betterlite_secret_managers::google_secret_manager::settings::{
    Options as GoogleOptions, Settings as GoogleSecretSettings,
};
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::aws_http::AwsHttpTransport;
use betterlite_secret_managers::secret_read_dispatch::conjur_http::ConjurHttpTransport;
use betterlite_secret_managers::secret_read_dispatch::http_transport::TlsVerification;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    AwsSecretsManagerClient, SyncSecretReader,
};
use betterlite_secret_managers::secret_read_dispatch::reqwest_exchange::ReqwestExchange;
use betterlite_secret_managers::secret_read_dispatch::vault_http::VaultHttpTransport;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_secret_managers::vault::HashicorpSecretManager;
use tokio::time::Instant as TokioInstant;

use self::custom::{ConfigFile, custom_client};
use self::dispatch_params::dispatch_settings;
use super::error::ConfigBootError;

const AZURE_URI_NOT_SET: &str =
    "Error when loading keys from Azure Key Vault: AZURE_KEY_VAULT_URI is not set.";
const AWS_KMS_STEP: &str = "initializing the AWS KMS client";
const AWS_SECRET_MANAGER_STEP: &str = "initializing the AWS Secrets Manager client";

type SelectedClient = (SecretManagerClient, Option<Arc<dyn StoredKeyWriter>>);
type SelectedManager = Option<SelectedClient>;

pub fn select_secret_manager(
    key_management_system: Option<&str>,
    key_management_settings: &Settings,
    config_file: Option<ConfigFile<'_>>,
    env: &BTreeMap<String, String>,
    litellm_ssl_verify: Option<&VerifySetting>,
) -> Result<ManagerState, ConfigBootError> {
    let Some(name) = key_management_system else {
        return Ok(unselected_manager());
    };
    let system = parse_system(name).ok_or(ConfigBootError::InvalidKeyManagementSystem)?;
    let Some((client, writer)) = build_client(
        system,
        key_management_settings,
        config_file,
        env,
        litellm_ssl_verify,
    )?
    else {
        return Ok(unselected_manager());
    };
    Ok(ManagerState {
        client,
        settings: Some(dispatch_settings(key_management_settings)),
        system: Some(system),
        access_mode: key_management_settings.access_mode,
        hosted_keys: key_management_settings.hosted_keys.clone(),
        writer,
    })
}

// LiteLLM compares against KeyManagementSystem's snake_case values; "local" has no branch
fn parse_system(name: &str) -> Option<KeyManagementSystem> {
    match name {
        "azure_key_vault" => Some(KeyManagementSystem::AzureKeyVault),
        "google_kms" => Some(KeyManagementSystem::GoogleKms),
        "aws_secret_manager" => Some(KeyManagementSystem::AwsSecretManager),
        "aws_kms" => Some(KeyManagementSystem::AwsKms),
        "google_secret_manager" => Some(KeyManagementSystem::GoogleSecretManager),
        "hashicorp_vault" => Some(KeyManagementSystem::HashicorpVault),
        "cyberark" => Some(KeyManagementSystem::Cyberark),
        "custom" => Some(KeyManagementSystem::Custom),
        _ => None,
    }
}

const fn unselected_manager() -> ManagerState {
    ManagerState {
        client: SecretManagerClient::Uninitialized,
        settings: None,
        system: None,
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }
}

fn build_client(
    system: KeyManagementSystem,
    settings: &Settings,
    config_file: Option<ConfigFile<'_>>,
    env: &BTreeMap<String, String>,
    litellm_ssl_verify: Option<&VerifySetting>,
) -> Result<SelectedManager, ConfigBootError> {
    match system {
        KeyManagementSystem::HashicorpVault => {
            reader_client(ReaderManager::Vault, env, litellm_ssl_verify).map(Some)
        }
        // CyberArk resolves its own CYBERARK_SSL_VERIFY, so it takes no litellm setting
        KeyManagementSystem::Cyberark => {
            reader_client(ReaderManager::Cyberark, env, None).map(Some)
        }
        KeyManagementSystem::AzureKeyVault => Ok(azure_client(env).map(|client| (client, None))),
        KeyManagementSystem::GoogleKms => validated_client(
            validate_google_kms(env),
            "initializing the Google KMS client",
        ),
        KeyManagementSystem::AwsKms => Ok(Some((aws_kms_client(env)?, None))),
        KeyManagementSystem::AwsSecretManager => {
            let (client, writer) = aws_secret_client(settings, env)?;
            Ok(Some((client, Some(writer))))
        }
        KeyManagementSystem::GoogleSecretManager => validated_client(
            GoogleSecretSettings::resolve(env, GoogleOptions::default()),
            "initializing the Google Secret Manager client",
        ),
        KeyManagementSystem::Custom => {
            let Some(client) = custom_client(settings, config_file)? else {
                return Ok(None);
            };
            Ok(Some((client, None)))
        }
        KeyManagementSystem::Local => Err(ConfigBootError::InvalidKeyManagementSystem),
    }
}

#[derive(Clone, Copy)]
enum ReaderManager {
    Vault,
    Cyberark,
}

// Both readers take the same clock and error step, so one function builds either
fn reader_client(
    reader: ReaderManager,
    env: &BTreeMap<String, String>,
    litellm_ssl_verify: Option<&VerifySetting>,
) -> Result<SelectedClient, ConfigBootError> {
    let clock: Clock = Arc::new(TokioInstant::now);
    let exchange = Arc::new(ReqwestExchange::default());
    match reader {
        ReaderManager::Vault => {
            let transport = VaultHttpTransport {
                exchange,
                tls: vault_tls(env, litellm_ssl_verify),
            };
            let manager = Arc::new(
                HashicorpSecretManager::new(env, transport, clock).map_err(|source| {
                    step_error("initializing the Vault secret manager", source)
                })?,
            );
            let client: Arc<dyn SyncSecretReader> =
                Arc::<HashicorpSecretManager<VaultHttpTransport>>::clone(&manager);
            let writer: Arc<dyn StoredKeyWriter> = manager;
            Ok((SecretManagerClient::Vault(client), Some(writer)))
        }
        ReaderManager::Cyberark => {
            let transport = ConjurHttpTransport { exchange };
            let manager = Arc::new(CyberArkSecretManager::new(env, transport, clock).map_err(
                |source| step_error("initializing the CyberArk secret manager", source),
            )?);
            let client: Arc<dyn SyncSecretReader> =
                Arc::<CyberArkSecretManager<ConjurHttpTransport>>::clone(&manager);
            let writer: Arc<dyn StoredKeyWriter> = manager;
            Ok((SecretManagerClient::CyberArk(client), Some(writer)))
        }
    }
}

fn step_error<E>(step: &'static str, source: E) -> ConfigBootError
where
    E: Error + Send + Sync + 'static,
{
    ConfigBootError::Step {
        step,
        source: Box::new(source),
    }
}

// The systems without a betterlite client yet validate their inputs and install NoneType
fn validated_client<T, E>(
    validated: Result<T, E>,
    step: &'static str,
) -> Result<SelectedManager, ConfigBootError>
where
    E: Error + Send + Sync + 'static,
{
    validated.map_err(|source| step_error(step, source))?;
    Ok(Some((SecretManagerClient::Uninitialized, None)))
}

// Vault gets the default httpx client, so get_ssl_verify decides: SSL_VERIFY, litellm_settings.ssl_verify, SSL_CERT_FILE
fn vault_tls(
    env: &BTreeMap<String, String>,
    litellm_ssl_verify: Option<&VerifySetting>,
) -> TlsVerification {
    if let Some(configured) = env
        .get("SSL_VERIFY")
        .filter(|value| !value.trim().is_empty())
    {
        return match text_to_bool(configured) {
            Some(true) => ca_file(env),
            Some(false) => TlsVerification::Disabled,
            None => TlsVerification::CaFile(PathBuf::from(configured)),
        };
    }
    match litellm_ssl_verify {
        Some(VerifySetting::Bool(false)) => TlsVerification::Disabled,
        Some(VerifySetting::Bool(true)) | None => ca_file(env),
        Some(VerifySetting::Path(path)) => match text_to_bool(path) {
            Some(true) => ca_file(env),
            Some(false) => TlsVerification::Disabled,
            None => TlsVerification::CaFile(PathBuf::from(path)),
        },
    }
}

// get_ssl_verify reads SSL_CERT_FILE once verification is on and the file exists
fn ca_file(env: &BTreeMap<String, String>) -> TlsVerification {
    match env.get("SSL_CERT_FILE") {
        Some(cert_file) if Path::new(cert_file).exists() => {
            TlsVerification::CaFile(PathBuf::from(cert_file))
        }
        Some(_) | None => TlsVerification::Enabled,
    }
}

// Without a URI LiteLLM installs no client, so secret reads stay on the environment
fn azure_client(env: &BTreeMap<String, String>) -> Option<SecretManagerClient> {
    if env
        .get("AZURE_KEY_VAULT_URI")
        .is_some_and(|uri| !uri.is_empty())
    {
        return Some(SecretManagerClient::Uninitialized);
    }
    tracing::error!(
        "Error when loading keys from Azure Key Vault: {AZURE_URI_NOT_SET} .Ensure you run `pip install azure-identity azure-keyvault-secrets`"
    );
    None
}

// LiteLLM's aws_kwargs: the nine AWS settings load_aws_secret_manager copies into AWSSecretsManagerV2
fn aws_key_management_settings(settings: &Settings) -> AwsKeyManagementSettings {
    AwsKeyManagementSettings {
        aws_region_name: settings.aws_region_name.clone(),
        aws_role_name: settings.aws_role_name.clone(),
        aws_session_name: settings.aws_session_name.clone(),
        aws_external_id: settings.aws_external_id.clone(),
        aws_profile_name: settings.aws_profile_name.clone(),
        aws_web_identity_token: settings.aws_web_identity_token.clone(),
        aws_sts_endpoint: settings.aws_sts_endpoint.clone(),
        replica_regions: settings.replica_regions.clone(),
        kms_key_id: settings.kms_key_id.clone(),
    }
}

fn aws_secret_client(
    settings: &Settings,
    env: &BTreeMap<String, String>,
) -> Result<(SecretManagerClient, Arc<dyn StoredKeyWriter>), ConfigBootError> {
    let client = Arc::new(
        secret_manager_client(env, &aws_key_management_settings(settings))
            .map_err(|source| step_error(AWS_SECRET_MANAGER_STEP, source))?,
    );
    let reader: Arc<dyn AwsSecretsManagerClient> =
        Arc::<AwsSecretsManager<AwsCredentialChain, AwsHttpTransport>>::clone(&client);
    let writer: Arc<dyn StoredKeyWriter> = Arc::new(AwsStoredKeyWriter(client));
    Ok((SecretManagerClient::AwsSecretManager(reader), writer))
}

fn aws_kms_client(env: &BTreeMap<String, String>) -> Result<SecretManagerClient, ConfigBootError> {
    validate_aws_kms(env).map_err(|source| step_error(AWS_KMS_STEP, source))?;
    let client = kms_client(env).map_err(|source| step_error(AWS_KMS_STEP, source))?;
    Ok(SecretManagerClient::AwsKms(Arc::new(client)))
}

pub mod custom;

mod dispatch_params;

mod tests;
