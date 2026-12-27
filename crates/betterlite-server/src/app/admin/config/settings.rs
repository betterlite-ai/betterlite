mod access;
mod audit;
mod managers;
mod prompts;
mod redis;
mod ui;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};

use async_trait::async_trait;
use axum::{Extension, Router, body::Body, http::Request};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_server_base::{auth_context::AuthContext, key_fields::values::Amount};
use betterlite_server_management::{
    config_override_support::environment::RuntimeEnvironment,
    proxy_request_contracts::user::NewUserRequestTeam, team_update::error::TeamUpdateError,
};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::{
    config_overlay_port::{ConfigOverlayPort, runtime_overrides::RuntimeOverrides},
    db_settings_reload::{
        SettingsReloadError,
        ports::{SemanticFilterConfig, SemanticFilterReload as _},
    },
    hooks::{
        mcp_semantic_filter::{SemanticFilterRuntime, SemanticToolFilterConfig},
        semantic_filter_proxy::SemanticFilterSlot,
    },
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
use betterlite_config::types::Config;

pub(crate) struct SettingsSlot {
    pub(crate) policy: Arc<LivePolicy>,
    pub(super) routers: OnceLock<SettingsRouters>,
    teams: Arc<Teams>,
}

impl SettingsSlot {
    pub(crate) fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            policy: Arc::new(LivePolicy::new(config, shared)),
            routers: OnceLock::new(),
            teams: Arc::default(),
        }
    }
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
    let pair = state.settings.routers.get_or_init(|| routes(state));
    let keyed = pair.keyed.clone().layer(Extension(app));
    router.merge(with_request_timeout(keyed))
}

pub(super) fn routes(state: &Arc<ServerState>) -> SettingsRouters {
    settings_api::routes(
        build(state),
        Arc::clone(&state.shared.config_sync.config_overlay),
    )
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
            overlay: Arc::clone(&shared.config_sync.config_overlay),
            overrides: Arc::clone(&shared.config_sync.runtime_overrides),
            live: Arc::clone(&shared.config_sync.live_config),
            logging: Arc::clone(&shared.proxy_logging),
            filter: Arc::clone(&shared.semantic_filter),
            runtime: Mutex::default(),
        }),
    };
    (signup, search)
}

struct SearchUpdates {
    overlay: Arc<dyn ConfigOverlayPort>,
    overrides: Arc<RuntimeOverrides>,
    live: Arc<AsyncMutex<ProxyConfigState>>,
    logging: Arc<ProxyLogging>,
    filter: Arc<SemanticFilterSlot>,
    runtime: Mutex<Option<Arc<dyn SemanticFilterRuntime>>>,
}

#[async_trait]
impl SearchReload for SearchUpdates {
    async fn reload(&self, kind: SearchKind) -> Result<(), SettingsReloadError> {
        let config = self.overlay.reload_config().await.map_err(|error| {
            tracing::warn!(%error, "could not reload the saved search settings");
            SettingsReloadError::LitellmSettingsNotAnObject
        })?;
        let key = kind.setting().as_str();
        let Some(value) = config
            .values
            .get("litellm_settings")
            .and_then(|section| section.get(key))
        else {
            return Ok(());
        };
        match kind {
            SearchKind::Semantic => {
                let block: SemanticToolFilterConfig = serde_json::from_value(value.clone())?;
                let settings = SemanticFilterConfig {
                    enabled: block.enabled.unwrap_or(false),
                    embedding_model: block.embedding_model,
                    top_k: block.top_k,
                    similarity_threshold: block.similarity_threshold,
                };
                // Disabling drops the hook. Keep its runtime for the next enable.
                let runtime = {
                    let mut cached = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(current) = self.filter.current() {
                        *cached = Some(Arc::clone(&current.runtime));
                    }
                    cached.clone()
                };
                let _installed = self.filter.rebuild(&settings, runtime.as_ref()).await;
            }
            SearchKind::ToolSearch => self.overrides.set(key, value.clone()),
            SearchKind::WebSearch => {
                self.live
                    .lock()
                    .await
                    .litellm_settings
                    .insert(key, value.clone())
                    .map_err(|error| {
                        tracing::warn!(%error, "web search is owned by the config file");
                        SettingsReloadError::LitellmSettingsNotAnObject
                    })?;
                let _active = self.websearch_active().await;
            }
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
