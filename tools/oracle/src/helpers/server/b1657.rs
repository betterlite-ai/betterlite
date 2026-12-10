use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_oracle_helper_api::{
    error::{HelperError, OrHelperError as _},
    helper::{Helper, HelperResult},
};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::signup_defaults_routes::{
    routes::router,
    state::SignupState,
    testing::{Fixture, Observations},
};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

#[derive(Deserialize)]
pub(crate) struct Input {
    path: String,
    body: Option<String>,
    config: BTreeMap<String, JsonValue>,
    teams: BTreeSet<String>,
    organizations: BTreeSet<String>,
    connected: bool,
    enabled: bool,
    failed_team: Option<String>,
    fail_save: Switch,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct Switch(bool);

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_config_error()?;
        runtime.block_on(observe(input))
    }
}

async fn observe(input: &Input) -> HelperResult {
    let fake = Arc::new(Fixture {
        config: input.config.clone(),
        teams: input.teams.clone(),
        organizations: input.organizations.clone(),
        failed_team: input.failed_team.clone(),
        fail_save: input.fail_save.0,
        reload_error: None,
        postgres: None,
        observed: Observations::default(),
    });
    let state = SignupState {
        config: Arc::new(ProxyConfigState::new(
            PathBuf::from("unused"),
            input.enabled,
        )),
        references: if input.connected {
            Some(Arc::<Fixture>::clone(&fake))
        } else {
            None
        },
        budgets: Arc::<Fixture>::clone(&fake),
        database: Some(Arc::<Fixture>::clone(&fake)),
        runtime: Arc::<Fixture>::clone(&fake),
        audit: Arc::<Fixture>::clone(&fake),
    };
    let (status, body) = send(input, state, Arc::clone(&fake)).await?;
    Ok(project(&fake, status, body))
}

fn project(fake: &Fixture, status: u16, body: JsonValue) -> JsonValue {
    let runtime = fake
        .observed
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let budgets = fake
        .observed
        .budgets
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let events = fake
        .observed
        .events
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let reloads = events.iter().filter(|event| *event == "reload").count();
    let team_reads = events
        .iter()
        .filter(|event| event.starts_with("teams:"))
        .count();
    json!({"status":status,"body":body,"runtime":runtime,"budgets":budgets,"reloads":reloads,"team_reads":team_reads})
}

async fn send(
    input: &Input,
    state: SignupState,
    fake: Arc<Fixture>,
) -> Result<(u16, JsonValue), Box<HelperError>> {
    let request = Request::builder()
        .method(if input.body.is_some() { "PATCH" } else { "GET" })
        .uri(&input.path)
        .extension(master_caller())
        .body(Body::from(input.body.clone().unwrap_or_default()))
        .or_config_error()?;
    let response = router(state, Arc::<Fixture>::clone(&fake))
        .oneshot(request)
        .await
        .or_config_error()?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1_048_576)
        .await
        .or_config_error()?;
    let body = if status < 400 {
        serde_json::from_slice::<JsonValue>(&bytes).or_config_error()?
    } else {
        JsonValue::Null
    };
    Ok((status, body))
}
