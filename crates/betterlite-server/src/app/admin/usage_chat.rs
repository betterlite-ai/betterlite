mod model;
mod stream;
mod tests;
mod wire;

use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_spend::daily_activity::recovery::reads::ProxyDailyActivityReads;
use betterlite_server_spend::daily_activity_common::dependencies::{
    StoreActivityDatabase, daily_activity_dependencies,
};
use chrono::{DateTime, Local, NaiveDate, Utc};

use crate::app::inference::completion_target::Client;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::state::ServerState;
use crate::usage_ai_chat::parts::UsageChatParts;
use crate::usage_ai_chat::source::DailyActivityUsageData;
use crate::usage_ai_chat_route;
use crate::usage_ai_chat_route::caller::GuardCallerId;
use crate::usage_ai_chat_route::state::{UsageAiChatState, UsageChatFactory};

use self::model::SdkUsageChatModel;

type Repository =
    DailyActivityRepository<StoreActivityDatabase, ProxyDailyActivityReads, fn() -> DateTime<Utc>>;

struct DbUsageChatFactory {
    database: Option<Arc<PostgresStore>>,
    model: SdkUsageChatModel,
}

impl UsageChatFactory for DbUsageChatFactory {
    type Model = SdkUsageChatModel;
    type Data = DailyActivityUsageData<Repository>;
    type Clock = fn() -> NaiveDate;

    fn parts(&self) -> UsageChatParts<Self::Model, Self::Data, Self::Clock> {
        let repository = self.database.as_ref().and_then(|store| {
            daily_activity_dependencies(
                Some(store),
                PostgresStore::clone(store),
                Arc::new(SpendLogHistory::default()),
            )
            .inspect_err(|error| tracing::error!(%error, "usage chat database unavailable"))
            .ok()
            .map(|dependencies| dependencies.repository)
        });
        UsageChatParts {
            model: self.model.clone(),
            data: DailyActivityUsageData { repository },
            clock: || Local::now().date_naive(),
        }
    }
}

fn chat_state(state: &ServerState) -> UsageAiChatState<DbUsageChatFactory> {
    let client = Client::from_server(state)
        .inspect_err(|error| tracing::error!(%error, "usage chat model unavailable"))
        .map(Arc::new)
        .map_err(Arc::new);
    let factory = DbUsageChatFactory {
        database: state.shared.db.as_ref().map(Arc::clone),
        model: SdkUsageChatModel { client },
    };
    UsageAiChatState {
        factory: Arc::new(factory),
        caller_id: Arc::new(GuardCallerId),
        ping_interval: state
            .config
            .sections
            .assistant_keepalive
            // ast-grep-ignore: no-long-names - the config field retains the LiteLLM setting name
            .sse_keepalive_ping_interval_seconds
            .clone(),
    }
}

pub(crate) fn mount_usage_chat(router: Router, state: &Arc<ServerState>) -> Router {
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    let guarded = usage_ai_chat_route::routes(chat_state(state))
        .route_layer(from_fn_with_state(auth, auth_route_patterns::stage));
    router.merge(guarded)
}
