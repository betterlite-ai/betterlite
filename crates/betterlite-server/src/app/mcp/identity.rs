pub mod access;
pub mod admission;
pub mod jwt;
pub mod settings;
pub mod subjects;
mod tests;

use std::sync::Arc;

use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::allowed_union::UnionSettings;
use betterlite_mcp::oauth_identity_binding::IdentityClock;
use betterlite_mcp::oauth_identity_binding::enforce::IdentityBinder;
use betterlite_mcp::oauth_identity_binding::jwks::IssuerJwks;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_mcp::mcp::active_subjects::ActiveSubjects;
use betterlite_server_mcp::mcp::bridge_prepare::BridgePrep;
use betterlite_server_mcp::mcp::outbound_credentials::{SystemWallClock, WallClock};
use chrono::Utc;

use self::access::live::LiveAccess;
use self::access::permissions::ServerObjectPermissions;
use self::access::servers::{LiveAccessibleSources, LiveServerAccess};
use self::admission::ServerUserReads;
use self::admission::keys::ServerKeys;
use self::jwt::ServerJwt;
use self::settings::IdentitySettings;
use self::subjects::{ServerSubjects, StoredCredentials, SubjectEmails};
use crate::app::mcp::core::McpCore;
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::app::mcp::toolsets::store::ToolsetStore;
use crate::state::ServerState;
use crate::state::end_user_identity::user_lookup;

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
    // B4671, B6591 and B4670 hold borrowed lookups and registry reads, so each check assembles them from this root
    pub access: Arc<LiveAccess>,
    pub server_access: Arc<LiveServerAccess>,
    pub accessible: Arc<LiveAccessibleSources>,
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
        let access = Arc::new(access_root(core, state));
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
            server_access: Arc::new(LiveServerAccess {
                access: Arc::clone(&access),
            }),
            accessible: Arc::new(LiveAccessibleSources {
                access: Arc::clone(&access),
            }),
            access,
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

// the access root: B4668's reads over the proxy's lookups and user_api_key_cache, and B10126's reload
fn access_root(core: &McpCore, state: &Arc<ServerState>) -> LiveAccess {
    let shared = &state.shared;
    let sections = &state.config.sections;
    LiveAccess {
        state: Arc::downgrade(state),
        core: core.clone(),
        settings: sections.mcp_access_requirements.clone(),
        union: UnionSettings {
            respects_scope: sections.mcp_allow_all_scope.respects_scope,
            toolset_ttl_secs: core.settings.toolset_ttl_secs,
        },
        permissions: ServerObjectPermissions {
            state: Arc::downgrade(state),
            database: shared.db.clone(),
            cache: AuthToolsetCache {
                cache: Arc::clone(&shared.auth_cache),
            },
            toolsets: Arc::new(ToolsetStore {
                db: shared.db.clone(),
                availability: Arc::new(Availability::default()),
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
            }),
            toolset_ttl_secs: core.settings.toolset_ttl_secs,
        },
        users: user_lookup(
            shared.db.clone().map(RoutedStores::writer_only).as_ref(),
            &shared.auth_cache,
            &state.end_user_identity.validation.settings,
            &state.auth_key_lookup.tasks,
        ),
        reload: ServerUserReads {
            state: Arc::downgrade(state),
            database: shared.db.is_some(),
        },
    }
}
