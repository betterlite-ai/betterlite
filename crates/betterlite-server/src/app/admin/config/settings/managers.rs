use std::sync::{Arc, Mutex, PoisonError};
use std::{fmt::Display, path::PathBuf};

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_secret_managers::{
    custom_interface::CustomParams,
    cyberark::CyberArkSecretManager,
    secret_contracts::stored_keys::StoredKeyWriter,
    secret_lookup::manager::{ManagerState, SharedManager},
    secret_read_dispatch::{
        SecretManagerClient,
        conjur_http::ConjurHttpTransport,
        http_transport::{
            ExchangeFuture, HttpError, HttpExchange, HttpRequest, HttpResponse, TlsVerification,
        },
        protocols::SyncSecretReader,
        reqwest_exchange::ReqwestExchange,
        settings::SecretManagerSettings,
        vault_http::VaultHttpTransport,
    },
    secret_types::KeyManagementSystem,
    vault::HashicorpSecretManager,
};
use betterlite_server_management::config_override_support::{
    environment::{EnvironmentSnapshot, RuntimeEnvironment},
    persist::DatabaseConfigOverrideStore,
    state::{OverrideRuntimeState, SecretManagerInitError},
};
use betterlite_server_ops::{
    cyberark_config_routes::{
        state::{CyberArkControl, CyberArkState, Runtime as CyberRuntime},
        store::CyberArkStore,
    },
    db_settings_reload::ports::SecretManagerSelection,
    vault_config_routes::{
        state::{Runtime as VaultRuntime, VaultControl, VaultState},
        store::VaultStore,
    },
};
use tokio::{runtime::Handle, task::block_in_place, time::Instant};

use crate::state::{ServerState, audit_sink::Parts};

type Vault = HashicorpSecretManager<VaultHttpTransport>;
type Cyber = CyberArkSecretManager<ConjurHttpTransport>;

// Config loading runs on a plain thread. LiveSecrets runs the same reader on
// Tokio's blocking pool, where reqwest's blocking exchange rejects the runtime handle.
#[derive(Default)]
pub struct ManagerExchange(ReqwestExchange);

impl HttpExchange for ManagerExchange {
    fn send(&self, request: HttpRequest) -> ExchangeFuture<'_> {
        self.0.send(request)
    }

    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        match Handle::try_current() {
            Ok(handle) => block_in_place(|| handle.block_on(self.0.send(request))),
            Err(_outside) => self.0.send_blocking(request),
        }
    }
}

pub(super) fn overrides(
    state: &ServerState,
    environment: &RuntimeEnvironment,
) -> (VaultState, CyberArkState) {
    let shared = &state.shared;
    let control = Control::new(state);
    let db = shared
        .routed_db
        .clone()
        .map(|stores| Arc::new(DatabaseConfigOverrideStore { stores }));
    let vault = VaultState {
        database: db.clone().map(|store| -> Arc<dyn VaultStore> { store }),
        cipher: Arc::clone(&shared.config_sync.cipher),
        runtime: Arc::new(Mutex::new(VaultRuntime {
            environment: environment.clone(),
            marker: OverrideRuntimeState::default(),
            control: Box::new(control.clone()),
        })),
        exchange: Arc::clone(&control.exchange),
        tls: control.tls.clone(),
        audit: Arc::<Parts>::clone(&shared.audit),
    };
    let cyber = CyberArkState {
        database: db.map(|store| -> Arc<dyn CyberArkStore> { store }),
        cipher: Arc::clone(&shared.config_sync.cipher),
        exchange: Arc::clone(&control.exchange),
        runtime: Arc::new(Mutex::new(CyberRuntime {
            environment: environment.clone(),
            marker: OverrideRuntimeState::default(),
            control: Box::new(control),
        })),
        audit: Arc::<Parts>::clone(&shared.audit),
    };
    (vault, cyber)
}

type ManagerPorts = (SecretManagerClient, Arc<dyn StoredKeyWriter>);

fn manager_ports<Manager, Failure>(
    created: Result<Manager, Failure>,
    reader: fn(Arc<dyn SyncSecretReader>) -> SecretManagerClient,
) -> Result<ManagerPorts, SecretManagerInitError>
where
    Manager: SyncSecretReader + StoredKeyWriter + 'static,
    Failure: Display,
{
    let manager = created.map_err(|error| SecretManagerInitError {
        message: error.to_string(),
    })?;
    let shared = Arc::new(manager);
    Ok((reader(Arc::<Manager>::clone(&shared)), shared))
}

// A probe needs the typed client only while its manager remains selected.
#[derive(Clone)]
struct Control {
    manager: SharedManager,
    settings: Settings,
    exchange: Arc<dyn HttpExchange>,
    tls: TlsVerification,
}

impl Control {
    fn new(state: &ServerState) -> Self {
        let shared = &state.shared;
        let tls = match TlsPolicy::resolve(&state.config, &shared.environment, None)
            .map(|policy| policy.verification)
        {
            Ok(Verification::CaFile(path)) => TlsVerification::CaFile(PathBuf::from(path)),
            Ok(Verification::Disabled) => TlsVerification::Disabled,
            Ok(Verification::Enabled) | Err(_) => TlsVerification::Enabled,
        };
        Self {
            manager: Arc::clone(&shared.secrets.manager),
            settings: state.config.sections.key_management_settings.clone(),
            exchange: Arc::new(ManagerExchange::default()),
            tls,
        }
    }

    fn current(&self) -> Option<SecretManagerClient> {
        self.manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|selected| selected.client.clone())
    }
}

impl SecretManagerSelection for Control {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        let current = self.manager.read().unwrap_or_else(PoisonError::into_inner);
        current.as_ref()?.system
    }

    fn drop_active_manager(&mut self) {
        *self.manager.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        let exchange = Arc::clone(&self.exchange);
        let clock = Arc::new(Instant::now);
        let (client, writer) = match kind {
            KeyManagementSystem::HashicorpVault => {
                let transport = VaultHttpTransport {
                    exchange,
                    tls: self.tls.clone(),
                };
                let vault = Vault::new(&environment.values, transport, clock);
                manager_ports(vault, SecretManagerClient::Vault)
            }
            KeyManagementSystem::Cyberark => {
                let cyber =
                    Cyber::new(&environment.values, ConjurHttpTransport { exchange }, clock);
                manager_ports(cyber, SecretManagerClient::CyberArk)
            }
            KeyManagementSystem::AwsKms
            | KeyManagementSystem::AwsSecretManager
            | KeyManagementSystem::GoogleSecretManager
            | KeyManagementSystem::GoogleKms
            | KeyManagementSystem::AzureKeyVault
            | KeyManagementSystem::Local
            | KeyManagementSystem::Custom => Err(SecretManagerInitError {
                message: "unsupported override manager".to_owned(),
            }),
        }?;
        let selected = Arc::new(ManagerState {
            client,
            settings: Some(SecretManagerSettings {
                primary_secret_name: self.settings.primary_secret_name.clone(),
                optional_params: CustomParams::new(),
            }),
            system: Some(kind),
            access_mode: self.settings.access_mode,
            hosted_keys: self.settings.hosted_keys.clone(),
            writer: Some(writer),
        });
        *self.manager.write().unwrap_or_else(PoisonError::into_inner) = Some(selected);
        Ok(())
    }
}

impl VaultControl for Control {
    fn vault_client(&self) -> Option<Arc<Vault>> {
        let SecretManagerClient::Vault(reader) = self.current()? else {
            return None;
        };
        reader.vault_client()
    }
}

impl CyberArkControl for Control {
    fn cyberark_client(&self) -> Option<Arc<Cyber>> {
        let SecretManagerClient::CyberArk(reader) = self.current()? else {
            return None;
        };
        reader.cyberark_client()
    }
}
