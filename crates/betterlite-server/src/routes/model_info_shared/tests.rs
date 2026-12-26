#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::model_info::{LiveSources, SelfHostedLookups};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;
use serde::Deserialize;

use super::{SpecOfRowError, spec_of_row};
use crate::routes::tests::state_for;
use crate::state::ServerState;

// A deployment only the installed router holds: no model_info.id, an organization the generated id covers, and a key no row may show.
const STORED_DEPLOYMENT: &str = "
- model_name: stored
  litellm_params: {model: openai/gpt-4o, api_key: sk-stored-secret, organization: org-a}
  model_info: {description: synced from the database}
";

pub(crate) const STORED_SECRET: &str = "sk-stored-secret";

// A test config's model_list as startup reads it, with every raw key the typed config leaves out.
#[derive(Deserialize)]
struct FileModels {
    #[serde(default)]
    model_list: Vec<ModelEntry>,
}

// A router over a config's settings and the given deployments, every raw key kept, as startup and the database sync build one.
pub(crate) fn router_over(config: &Config, entries: Vec<ModelEntry>) -> ProxyRouter {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    parts.entries = entries;
    ProxyRouter::build(parts).expect("the fixture router builds")
}

// The router a database sync installs over the state's config, holding STORED_DEPLOYMENT only; answers the id that router generated.
pub(crate) fn install_stored(state: &ServerState) -> String {
    let entries: Vec<ModelEntry> =
        serde_saphyr::from_str(STORED_DEPLOYMENT).expect("the stored deployment decodes");
    let id = generate_model_id(&entries[0].model_name, &entries[0].litellm_params);
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );
    id
}

// The config file loaded, with no router in the handle yet, as a proxy before startup installs one.
pub(crate) fn loaded_state(source: &str) -> Arc<ServerState> {
    let lookup = BTreeMap::<String, String>::new();
    state_for(&ConfigLoader { lookup }.load(source).expect("config"))
}

// The routes build no router, so a test installs the one startup builds from the file's raw model_list.
pub(crate) fn state_of(source: &str) -> Arc<ServerState> {
    let state = loaded_state(source);
    let models: FileModels = serde_saphyr::from_str(source).expect("the model_list decodes");
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, models.model_list))
    );
    state
}

// The live router startup installs, its first deployment carrying the given max_input_tokens.
pub(crate) fn install_live_router(state: &ServerState, limit: &Json) {
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts.entries[0]
        .model_info
        .insert("max_input_tokens".to_owned(), limit.clone());
    let live = LiveSources {
        model_cost: Arc::clone(&state.shared.model_cost),
        lookups: SelfHostedLookups {
            client: state.shared.client.clone(),
            credentials: SelfHostedCredentials::from_config(&state.config),
        },
    };
    let router = ProxyRouter::build_live(parts, live).expect("the live router builds");
    assert!(state.shared.router.install(router));
}

#[test]
fn the_spec_carries_only_the_top_level_extras() {
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text("id-first".to_owned()));
    info.insert("nullable".to_owned(), Json::Null);
    let mut row = JsonObject::new();
    row.insert("model_name".to_owned(), Json::Text("first".to_owned()));
    row.insert("litellm_params".to_owned(), Json::Object(JsonObject::new()));
    row.insert("model_info".to_owned(), Json::Object(info));
    row.insert("openai_client".to_owned(), Json::Text("None".to_owned()));
    let spec = spec_of_row(&row).expect("spec");
    assert_eq!(spec.model_name.as_str(), "first");
    assert_eq!(
        spec.extra.get("openai_client"),
        Some(&Json::Text("None".to_owned()))
    );
    assert!(spec.extra.get("model_name").is_none());
    assert!(spec.extra.get("litellm_params").is_none());
    assert!(spec.extra.get("model_info").is_none());
    // DeploymentSpec::new drops nulls, and the listing keeps an enriched model_info's null keys
    assert!(matches!(spec.model_info.get("nullable"), Some(Json::Null)));
}

#[test]
fn a_spec_error_carries_the_status_and_message_each_route_answers() {
    let message = "litellm_params is not an object".to_owned();
    let v1 = ModelInfoError::from(SpecOfRowError(message.clone()));
    assert_eq!(v1.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v1.detail, Json::Text(message.clone()));
    let v2 = ModelInfoV2Error::from(SpecOfRowError(message.clone()));
    match v2 {
        ModelInfoV2Error::Detail { status, detail } => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(detail, Json::Text(message));
        }
        ModelInfoV2Error::DatabaseUnavailable | ModelInfoV2Error::Internal(_) => {
            panic!("a spec error answers the detail envelope")
        }
    }
}
