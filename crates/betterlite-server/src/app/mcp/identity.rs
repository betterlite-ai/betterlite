pub mod access;
pub mod admission;
pub mod jwt;
pub mod settings;
pub mod subjects;
mod tests;

use std::sync::Arc;

use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_mcp::oauth_identity_binding::IdentityClock;
use betterlite_mcp::oauth_identity_binding::enforce::IdentityBinder;
use betterlite_mcp::oauth_identity_binding::jwks::IssuerJwks;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_mcp::mcp::active_subjects::ActiveSubjects;
use betterlite_server_mcp::mcp::bridge_prepare::BridgePrep;
use betterlite_server_mcp::mcp::outbound_credentials::{SystemWallClock, WallClock};
use chrono::Utc;

use self::admission::keys::ServerKeys;
use self::jwt::ServerJwt;
use self::settings::IdentitySettings;
use self::subjects::{ServerSubjects, StoredCredentials, SubjectEmails};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::state::ServerState;

// B4659's enforce_oauth_identity_binding and credential_binding_matches over the server's ports
pub type McpBinder = IdentityBinder<UpstreamOauthClient, SubjectEmails, StoredCredentials>;

// B4666's prepare_bridge_mint, prepare_bridge_refresh and finish_bridge_mint over the same subjects and the proxy's JWT stage
pub type McpBridge = BridgePrep<ServerSubjects, ServerJwt>;

// MCPRequestHandler's globals as one value per process, which the OAuth and route wiring borrow
pub struct McpIdentity {
    pub settings: IdentitySettings,
    // built once and owner of the one IssuerJwks, so its JWKS cache spans every identity binding check
    pub binder: Arc<McpBinder>,
    pub credentials: Arc<StoredCredentials>,
    pub subjects: Arc<ActiveSubjects<ServerSubjects>>,
    pub emails: Arc<SubjectEmails>,
    pub bridge: Arc<McpBridge>,
    pub keys: Arc<ServerKeys>,
}

impl McpIdentity {
    // the auth slots the subject reads install live on the server state, not on Shared
    #[must_use]
    pub fn build(core: &McpCore, state: &Arc<ServerState>) -> Self {
        let settings = IdentitySettings::new(&core.settings, &state.config);
        let clock: Arc<dyn WallClock> = Arc::new(SystemWallClock);
        let subjects = Arc::new(ActiveSubjects {
            store: ServerSubjects {
                state: Arc::downgrade(state),
                database: state.shared.db.clone(),
                clock: Arc::clone(&clock),
            },
            settings: settings.subjects.clone(),
            secret: state.config.general_settings.cipher.signing_key.clone(),
            clock,
            nonces: Arc::new(OsNonces),
        });
        Self {
            binder: Arc::new(binder(core, state, &subjects)),
            credentials: Arc::new(StoredCredentials {
                table: core.credentials.clone(),
            }),
            emails: Arc::new(SubjectEmails {
                subjects: Arc::clone(&subjects),
            }),
            bridge: Arc::new(bridge(state, &subjects, &settings)),
            keys: Arc::new(ServerKeys {
                state: Arc::downgrade(state),
                master: state.config.general_settings.master_key.clone(),
            }),
            subjects,
            settings,
        }
    }
}

// the binding checks own the one IssuerJwks over an Oauth2Check client and read the same subjects and credential table
fn binder(
    core: &McpCore,
    state: &ServerState,
    subjects: &Arc<ActiveSubjects<ServerSubjects>>,
) -> McpBinder {
    let clock: IdentityClock = Arc::new(Utc::now);
    let client = UpstreamOauthClient {
        client: state.shared.http.clone(),
        // the Oauth2Check client's default timeout
        deadline: TOKEN_INFO_TIMEOUT,
    };
    IdentityBinder::new(
        IssuerJwks::new(client, Arc::clone(&clock)),
        SubjectEmails {
            subjects: Arc::clone(subjects),
        },
        StoredCredentials {
            table: core.credentials.clone(),
        },
        clock,
    )
}

// _resolve_jwt_auth's gate is read once: enable_jwt_auth True, premium_user True and a prisma client
fn bridge(
    state: &Arc<ServerState>,
    subjects: &ActiveSubjects<ServerSubjects>,
    settings: &IdentitySettings,
) -> McpBridge {
    let dispatch = &state.auth_backend_dispatch.settings;
    let shared = &state.shared;
    BridgePrep {
        subjects: subjects.clone(),
        jwt: ServerJwt {
            state: Arc::downgrade(state),
            enabled: dispatch.flags.enable_jwt_auth.0
                && shared.proxy_logging.premium_user()
                && shared.db.is_some(),
            mapping: dispatch.mapping_configured,
        },
        settings: settings.bridge.clone(),
    }
}
