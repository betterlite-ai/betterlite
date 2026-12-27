mod access;
mod audit;
mod managers;
mod prompts;
mod redis;
mod ui;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

use async_trait::async_trait;
use axum::{Extension, Router, body::Body, http::Request};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_server_base::{auth_context::AuthContext, key_fields::values::Amount};
use betterlite_server_management::{
    config_override_support::environment::RuntimeEnvironment,
    proxy_request_contracts::user::NewUserRequestTeam, team_update::error::TeamUpdateError,
};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::{
    db_settings_reload::SettingsReloadError,
    search_settings_routes::{decode::SearchKind, reload::SearchReload, state::SearchState},
    settings_api::{self, ParentRoutes, SettingsRouters, SettingsState},
    signup_defaults_routes::{budgets::TeamBudgets, references::References, state::SignupState},
};
use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use self::audit::SettingsAudit;
use crate::proxy_logging::state::{ProxyLogging, callbacks::callbacks};
use crate::routes::with_request_timeout;
use crate::shared_ports::audit::ConfigAuditLog;
use crate::state::{ServerState, auth_request_policy::LivePolicy, shared::Shared};

pub(crate) struct SettingsSlot {
    pub(crate) policy: Arc<LivePolicy>,
    routers: Mutex<Option<Arc<SettingsRouters>>>,
    teams: Arc<Teams>,
}

impl SettingsSlot {
    pub(crate) fn new(config: &Config, shared: &Shared) -> Self {
        let snapshot = Arc::clone(&shared.config_sync.policy);
        snapshot.seed.call_once(|| {
            if let Ok(mut initial) = shared.config_sync.live_config.try_lock() {
                // In-memory servers have no file overlay. A remount must preserve even an empty policy.
                if initial.config_file_path.as_os_str().is_empty()
                    && initial.general_settings.iter().next().is_none()
                {
                    initial.general_settings.load_yaml(initial_policy(config));
                }
                snapshot.publish(&initial);
            }
        });
        let policy = Arc::new(LivePolicy {
            store: Arc::clone(&shared.general_settings),
            snapshot,
        });
        Self {
            policy,
            routers: Mutex::default(),
            teams: Arc::default(),
        }
    }
}

fn initial_policy(config: &Config) -> BTreeMap<String, JsonValue> {
    let policy = &config.sections.auth_request_policy;
    let mut fields = BTreeMap::new();
    if let Some(ips) = &policy.allowed_ips {
        fields.insert("allowed_ips".to_owned(), JsonValue::from(ips.clone()));
    }
    if policy.use_x_forwarded_for {
        fields.insert("use_x_forwarded_for".to_owned(), JsonValue::Bool(true));
    }
    if let Some(routes) = &policy.allowed_routes {
        fields.insert("allowed_routes".to_owned(), JsonValue::from(routes.clone()));
    }
    if let Some(limit) = policy.max_request_size_mb {
        fields.insert("max_request_size_mb".to_owned(), JsonValue::from(limit));
    }
    if let Some(limit) = policy.max_response_size_mb {
        fields.insert("max_response_size_mb".to_owned(), JsonValue::from(limit));
    }
    if let Some(header) = &config.sections.auth_headers.custom_key_header_name {
        fields.insert(
            "litellm_key_header_name".to_owned(),
            JsonValue::from(header.as_str()),
        );
    }
    fields
}

// The mount owns the team handler so the cached settings state can hold a weak reference.
pub(super) fn mount_keyed(router: Router, state: &Arc<ServerState>) -> Router {
    let app = Arc::new(router.clone());
    *state
        .settings
        .teams
        .0
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&app);
    let pair = routes(state);
    let keyed = pair.keyed.clone().layer(Extension(app));
    router.merge(with_request_timeout(keyed))
}

pub(in crate::app::admin) fn routes(state: &Arc<ServerState>) -> Arc<SettingsRouters> {
    let mut slot = state
        .settings
        .routers
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(slot.get_or_insert_with(|| {
        Arc::new(settings_api::routes(
            build(state),
            Arc::clone(&state.shared.config_sync.config_overlay),
        ))
    }))
}

pub(super) fn build(state: &Arc<ServerState>) -> SettingsState {
    let shared = &state.shared;
    let environment = RuntimeEnvironment {
        boot: shared.environment.clone(),
        overlay: BTreeMap::new(),
    };
    let (vault, cyberark) = managers::overrides(state, &environment);
    let log = Arc::new(ConfigAuditLog {
        sink: Arc::clone(&shared.audit.sink),
    });
    let audit = Arc::new(SettingsAudit::from(shared.audit.as_ref()));
    let (signup, search) = defaults(state, &log);
    SettingsState {
        prompt_cache: prompts::routes(state),
        // routes.rs mounts all three directly, two outside the route admission gate.
        parent: ParentRoutes {
            estimates: Router::new(),
            compliance: Router::new(),
            releases: Router::new(),
        },
        cost: Arc::clone(&shared.cost_settings),
        coordination: redis::coordination(shared, Arc::<SettingsAudit>::clone(&audit)),
        signup,
        search,
        allowed_ips: access::allowed_ips(state),
        ui: ui::flags(state, audit),
        sso: access::sso(state, &environment),
        theme: ui::theme(state, log, environment),
        callbacks: Arc::clone(&shared.callbacks),
        banner: ui::banner(shared),
        vault,
        cyberark,
    }
}

fn defaults(state: &ServerState, log: &Arc<ConfigAuditLog>) -> (SignupState, SearchState) {
    let shared = &state.shared;
    let fields = &shared.general_settings.state;
    let references = shared.db.clone().map(|db| -> Arc<dyn References> { db });
    let signup = SignupState {
        config: Arc::<AsyncMutex<ProxyConfigState>>::clone(&shared.config_sync.live_config),
        references,
        budgets: Arc::<Teams>::clone(&state.settings.teams),
        database: fields.database.as_ref().map(|db| Arc::clone(&db.store)),
        runtime: Arc::clone(&shared.setting_publisher),
        audit: Arc::<ConfigAuditLog>::clone(log),
    };
    let search = SearchState {
        config: Arc::clone(&signup.config),
        database: signup.database.clone(),
        runtime: Arc::clone(&shared.setting_publisher),
        audit: Arc::clone(&signup.audit),
        callbacks: Arc::clone(&shared.callbacks),
        reinitialize: Arc::new(SearchUpdates {
            reload: shared.config_sync.search_reload.clone(),
            logging: Arc::clone(&shared.proxy_logging),
        }),
    };
    (signup, search)
}

struct SearchUpdates {
    reload: Option<Arc<dyn SearchReload>>,
    logging: Arc<ProxyLogging>,
}

#[async_trait]
impl SearchReload for SearchUpdates {
    async fn reload(&self, kind: SearchKind) -> Result<(), SettingsReloadError> {
        if let Some(port) = &self.reload {
            port.reload(kind).await?;
        }
        Ok(())
    }

    async fn websearch_active(&self) -> bool {
        callbacks(&self.logging)
            .await
            .iter()
            .any(|entry| entry.class_name() == "WebSearchInterceptionLogger")
    }
}

#[derive(Default)]
struct Teams(RwLock<Weak<Router>>);

#[derive(Serialize)]
struct Budget<'team> {
    team_id: &'team str,
    team_member_budget: Option<Amount>,
}

#[async_trait]
impl TeamBudgets for Teams {
    async fn update(
        &self,
        team: &NewUserRequestTeam,
        caller: &Principal,
    ) -> Result<(), TeamUpdateError> {
        let app = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
            .ok_or_else(|| TeamUpdateError::plain("team routes unavailable"))?;
        let payload = Budget {
            team_id: &team.team_id,
            team_member_budget: team.max_budget_in_team,
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
        let request = Request::post("/team/update")
            .extension(AuthContext {
                principal: caller.clone(),
            })
            .body(Body::from(body))
            .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
        let Ok(reply) = Router::clone(&app).oneshot(request).await;
        if reply.status().is_success() {
            return Ok(());
        }
        Err(TeamUpdateError::http(
            reply.status().as_u16(),
            "team member budget update failed",
        ))
    }
}
