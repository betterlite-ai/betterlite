use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::NoTls;

use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::config_boot::test_support::secret_lookup;
use crate::db_config_overlay::state::{OverlayState, RuntimeEffect, RuntimeSink};
use crate::deployment_sync::database::DatabaseUiSettings;
use crate::deployment_sync::ports::UiSettingsSync as _;

const UI_SETTINGS_SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_UISettings" (
    "id" TEXT PRIMARY KEY,
    "ui_settings" JSONB
);
"#;
const SEED_SQL: &str = r#"INSERT INTO "LiteLLM_UISettings" ("id", "ui_settings") VALUES ('ui_settings', $1::text::jsonb)"#;
const DROP_SQL: &str = r#"DROP TABLE "LiteLLM_UISettings""#;
const PAYLOAD: &str = r#"{"forward_client_headers_to_llm_api": true}"#;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct UiDatabase {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
    availability: Availability,
}

impl UiDatabase {
    async fn start() -> Self {
        let configured = Environment::parse_from(["sync-wiring-database-ui-tests"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            configured.as_ref(),
            vec![UI_SETTINGS_SCHEMA.to_owned()],
        )
        .resolve()
        .await
        .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
            availability: Availability::default(),
        }
    }

    fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        }
    }

    async fn seed_row(&self) {
        let client = self.store.session().await.expect("a fixture session");
        client
            .execute(SEED_SQL, &[&PAYLOAD])
            .await
            .expect("the ui settings row seeds");
    }

    async fn drop_table(&self) {
        let client = self.store.session().await.expect("a fixture session");
        client
            .batch_execute(DROP_SQL)
            .await
            .expect("the ui settings table drops");
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

struct NoRuntime;

impl RuntimeSink for NoRuntime {
    fn apply(&self, _effect: RuntimeEffect) {}
}

fn overlay_state() -> OverlayState {
    let config = ProxyConfigState::new(PathBuf::from("/etc/betterlite/config.yaml"), false);
    let runtime: Arc<dyn RuntimeSink> = Arc::new(NoRuntime);
    OverlayState {
        policy: Arc::new(RunningSettings::from(&config)),
        config: Arc::new(AsyncMutex::new(config)),
        secrets: RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None))),
        runtime,
        startup_pass_through: Vec::new(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    }
}

async fn live_flag(state: &OverlayState) -> Option<JsonValue> {
    let live = state.live_config();
    let config = live.lock().await;
    let flag = config
        .general_settings
        .get("forward_client_headers_to_llm_api")
        .cloned();
    drop(config);
    flag
}

// sync_ui_settings_to_general_settings: the stored row reaches live config, while a failed read leaves the flags it had
#[tokio::test]
async fn database_ui_settings_syncs_a_stored_row_and_keeps_it_on_a_failed_read() {
    let database = UiDatabase::start().await;
    database.seed_row().await;
    let sync = DatabaseUiSettings;
    let mut state = overlay_state();
    let client = database.client();
    sync.sync_ui_settings(Some(client), &mut state).await;
    assert_eq!(live_flag(&state).await, Some(JsonValue::Bool(true)));
    database.drop_table().await;
    sync.sync_ui_settings(Some(client), &mut state).await;
    assert_eq!(live_flag(&state).await, Some(JsonValue::Bool(true)));
    database.close().await;
}
