mod registry;

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::Section as _;
use betterlite_config::sections::content_filter_inputs::Raw;
use betterlite_core::api::managed_store_access::lookup::ManagedStoreLookup;
use betterlite_core::api::vector_store_access::VectorStoreAccess;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_core::rag::store_authorization::options::{
    ingest_provider_error, merge_ingest_options,
};
use betterlite_core::rag::store_authorization::{AuthorizedStores, authorize_nested};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_openai::openai_base_config::Object;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use self::registry::{Offline, Registry};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    settings: BTreeMap<String, String>,
    team_id: String,
    stores: Vec<LiteLlmManagedVectorStore>,
    ingest_options: Value,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let config = Raw::default().convert(&input.settings).or_config_error()?;
        let registry = Registry {
            stores: &input.stores,
            checked: Mutex::default(),
        };
        let lookup = ManagedStoreLookup {
            registry: Some(&registry),
            database: false,
            rows: &Offline,
            cache: &Offline,
        };
        let access = VectorStoreAccess {
            permissions: &Offline,
            session_teams: &Offline,
            teams: &Offline,
        };
        let fields = BTreeMap::from([(
            "team_id".to_owned(),
            JsonData::String(input.team_id.clone()),
        )]);
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()?;
        let runtime = Builder::new_current_thread().build()?;
        let result = runtime.block_on(authorize_nested(
            &input.ingest_options,
            config.max_recurse_depth,
            &lookup,
            &access,
            &auth,
        ));
        let checked = registry
            .checked
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let (status, options) = match result {
            Err(error) => (error.status(), None),
            Ok(stores) => project(&input.ingest_options, &stores)?,
        };
        Ok(json!({"status":status,"checked":checked,"options":options}))
    }
}

fn project(
    ingest: &Value,
    stores: &AuthorizedStores,
) -> Result<(u16, Option<Object>), Box<HelperError>> {
    let Some(caller) = ingest.get("vector_store").and_then(Value::as_object) else {
        return Ok((400, None));
    };
    let store = caller
        .get("vector_store_id")
        .and_then(Value::as_str)
        .and_then(|id| stores.as_ref().get(id));
    let options = merge_ingest_options(caller, store, registration).or_value_error()?;
    if ingest_provider_error(options.as_ref()).is_some() {
        return Ok((400, None));
    }
    Ok((200, Some(options.as_ref().clone())))
}

// The cases put all registration fields in litellm_params, the projection the server supplies.
fn registration(store: &ManagedVectorStore) -> Result<Object, serde_json::Error> {
    store.0.litellm_params.as_ref().map_or_else(
        || Ok(Object::new()),
        |params| serde_json::from_value(params.clone()),
    )
}
