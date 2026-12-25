use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::password_policy::Settings as PolicySettings;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_management::password_policy::breach::{
    BreachChecker, HIBP_RANGE_API_BASE, HIBP_TIMEOUT,
};
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use betterlite_server_management::ui_sessions::change::ChangePasswordDeps;
use betterlite_server_management::ui_sessions::logout::Logout;
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, UiSessionAudit, UiSessionRows, UserPasswords,
};
use betterlite_server_management::ui_sessions::postgres::PostgresUiSessions;
use betterlite_server_management::ui_sessions::revoke::Revocation;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::audit_sink;

// scrypt holds 16 MiB per hash, so the pool bounds both CPU and memory.
const PASSWORD_HASH_WORKERS: usize = 4;

// The collaborators the two handlers read, resolved once when the router is built; the eviction port stays None until B734's key-object cache is wired.
pub(crate) struct UiSessionState {
    pub(crate) passwords: Option<Arc<dyn UserPasswords>>,
    pub(crate) rows: Option<Arc<dyn UiSessionRows>>,
    pub(crate) archive: Option<Arc<dyn SessionArchive>>,
    pub(crate) hasher: Arc<dyn PasswordHashing>,
    pub(crate) policy: PolicySettings,
    pub(crate) breach: Arc<dyn BreachScreening>,
    pub(crate) audit: Arc<dyn UiSessionAudit>,
}

impl UiSessionState {
    pub(crate) fn from_server(state: &Arc<ServerState>) -> Self {
        let store = cli_writer_store(state);
        let audit_parts = audit_sink::Slot::parts(state);
        let sink = Arc::clone(&audit_parts.sink);
        let audit: Arc<dyn UiSessionAudit> = sink;
        let passwords = store.as_ref().map(|writer| -> Arc<dyn UserPasswords> {
            Arc::new(PostgresUiSessions {
                store: Arc::clone(writer),
            })
        });
        let rows = store.as_ref().map(|writer| -> Arc<dyn UiSessionRows> {
            Arc::new(PostgresUiSessions {
                store: Arc::clone(writer),
            })
        });
        let archive = store.as_ref().map(|writer| -> Arc<dyn SessionArchive> {
            Arc::new(PostgresUiSessions {
                store: Arc::clone(writer),
            })
        });
        let policy = state.config.sections.password_policy.clone();
        let breach: Arc<dyn BreachScreening> = Arc::new(breach_checker(
            &state.shared.environment,
            policy.check_breached_passwords,
        ));
        Self {
            passwords,
            rows,
            archive,
            hasher: Arc::new(PasswordHasher::new(OsSalts, PASSWORD_HASH_WORKERS)),
            policy,
            breach,
            audit,
        }
    }

    pub(crate) fn change_deps(&self) -> ChangePasswordDeps<'_> {
        ChangePasswordDeps {
            passwords: self.passwords.as_deref(),
            revocation: Revocation {
                sessions: self.rows.as_deref(),
                archive: self.archive.as_deref(),
                eviction: None,
            },
            hasher: self.hasher.as_ref(),
            policy: &self.policy,
            breach: self.breach.as_ref(),
            audit: Some(self.audit.as_ref()),
        }
    }

    pub(crate) fn logout_deps(&self) -> Logout<'_> {
        Logout {
            sessions: self.rows.as_deref(),
            archive: self.archive.as_deref(),
            eviction: None,
        }
    }
}

// B899's construction: one HIBP client for the router; a failure leaves the check failing open.
pub(super) fn breach_checker(
    environment: &BTreeMap<String, String>,
    enabled: bool,
) -> Option<BreachChecker> {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), environment)
        .inspect_err(|error| {
            tracing::warn!("HIBP client: the proxy environment is invalid: {error}");
        })
        .ok()
        .map(Arc::new)
        .and_then(|policy| {
            ProxiedClient::outbound(&policy)
                .inspect_err(|error| tracing::warn!("HIBP client could not be built: {error}"))
                .ok()
        });
    policy.map(|client| BreachChecker {
        client,
        base: HIBP_RANGE_API_BASE.to_owned(),
        timeout: HIBP_TIMEOUT,
        enabled,
    })
}
