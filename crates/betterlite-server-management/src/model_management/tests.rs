#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use super::deprecation::{DeprecationSource, deprecations};
use super::error::DependencyError;
use super::group_info::{GroupInfoRequest, ModelGroupInfoProxy, model_group_info};
use super::ports::{CatalogRequest, GroupInfoPorts};
use crate::model_deprecation::types::{
    DeprecationStatus, ModelDeprecationInfo, ModelDeprecationResponse,
};
use crate::model_listing::ModelListingError;
use crate::model_listing::access::NotAMember;
use crate::model_listing::available::AvailableModelsRequest;
use async_trait::async_trait;
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionError;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::{Capability, ClientsideAuth, ModelGroupInfo};
use rust_decimal::Decimal;
use serde_json::Number;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    RouterNames,
    Catalog {
        proxy_model_list: Vec<String>,
        key_models: Vec<String>,
        team_models: Vec<String>,
        user_model: Option<String>,
        flags: ListingFlags,
    },
    Available {
        user_model: Option<String>,
        team_id: Option<String>,
        flags: ListingFlags,
    },
    Undiscoverable {
        names: Vec<String>,
        team_id: Option<String>,
    },
    Metadata {
        model_group: String,
    },
    Hidden {
        public_names: Vec<String>,
    },
}

#[derive(Default)]
struct FakePorts {
    router_names: Vec<String>,
    catalog_models: Vec<String>,
    available: Vec<String>,
    undiscoverable: BTreeSet<String>,
    metadata: BTreeMap<String, ModelGroupInfo>,
    hidden: BTreeSet<String>,
    public: Option<Vec<String>>,
    translator: BTreeMap<String, String>,
    fail_metadata: bool,
    fail_listing: bool,
    calls: Mutex<Vec<Call>>,
}

impl FakePorts {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl GroupInfoPorts for FakePorts {
    fn public_model_groups(&self) -> Option<Vec<String>> {
        self.public.clone()
    }

    fn internal_to_public(&self) -> BTreeMap<String, String> {
        self.translator.clone()
    }

    fn router_model_names(&self) -> Result<Vec<String>, DependencyError> {
        self.record(Call::RouterNames);
        Ok(self.router_names.clone())
    }

    async fn complete_catalog(
        &self,
        request: &CatalogRequest<'_>,
    ) -> Result<Vec<String>, DependencyError> {
        self.record(Call::Catalog {
            proxy_model_list: request.proxy_model_list.to_vec(),
            key_models: request.key_models.to_vec(),
            team_models: request.team_models.to_vec(),
            user_model: request.user_model.map(str::to_owned),
            flags: request.flags,
        });
        Ok(self.catalog_models.clone())
    }

    async fn available_models(
        &self,
        _auth: &UserAPIKeyAuth,
        request: &AvailableModelsRequest<'_>,
    ) -> Result<Vec<String>, DependencyError> {
        self.record(Call::Available {
            user_model: request.user_model.map(str::to_owned),
            team_id: request.team_id.map(str::to_owned),
            flags: request.flags,
        });
        if self.fail_listing {
            return Err(DependencyError::Listing(ModelListingError::NotAMember(
                NotAMember {
                    team_id: String::from("team-a"),
                },
            )));
        }
        Ok(self.available.clone())
    }

    async fn undiscoverable(
        &self,
        names: &[String],
        _auth: &UserAPIKeyAuth,
        team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, DependencyError> {
        let hidden = names
            .iter()
            .filter(|name| self.undiscoverable.contains(*name))
            .cloned()
            .collect();
        self.record(Call::Undiscoverable {
            names: names.to_vec(),
            team_id: team_id.map(str::to_owned),
        });
        Ok(hidden)
    }

    async fn model_group_metadata(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, DependencyError> {
        self.record(Call::Metadata {
            model_group: model_group.to_owned(),
        });
        if self.fail_metadata {
            return Err(DependencyError::Group(GroupInfoError::Lookup(
                LookupError::MalformedAlias {
                    alias: String::from("alias-a"),
                    field: "model",
                },
            )));
        }
        Ok(self.metadata.get(model_group).cloned())
    }

    async fn hidden_names(
        &self,
        _auth: &UserAPIKeyAuth,
        public_names: &[String],
    ) -> Result<BTreeSet<String>, DependencyError> {
        let mut hidden = BTreeSet::new();
        for name in public_names {
            if self.hidden.contains(name) {
                hidden.insert(name.clone());
            }
        }
        self.record(Call::Hidden {
            public_names: public_names.to_vec(),
        });
        Ok(hidden)
    }
}

fn empty_ports() -> FakePorts {
    FakePorts::default()
}

fn key(role: Option<UserRole>, team_id: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(assigned) = role {
        fields.insert(
            "user_role".to_owned(),
            JsonData::String(assigned.to_string()),
        );
    }
    if let Some(team) = team_id {
        fields.insert("team_id".to_owned(), JsonData::String(team.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn group(name: &str) -> ModelGroupInfo {
    ModelGroupInfo {
        model_group: name.to_owned(),
        providers: vec![String::from("openai")],
        max_input_tokens: None,
        max_output_tokens: None,
        input_cost_per_token: None,
        output_cost_per_token: None,
        input_cost_per_pixel: None,
        mode: Some(String::from("chat")),
        tpm: None,
        rpm: None,
        itpm: None,
        otpm: None,
        capabilities: BTreeSet::new(),
        supports_fast_mode: false,
        supported_reasoning_efforts: None,
        supported_openai_params: Some(Vec::new()),
        clientside_auth: None,
    }
}

const fn request(model_group: Option<&str>) -> GroupInfoRequest<'_> {
    GroupInfoRequest {
        model_group,
        user_model: None,
        infer_model_from_keys: true,
    }
}

// The flags both listings pass: no wildcard rows, no access-group scoping, only infer_model_from_keys varies.
const fn listing_flags(infer_model_from_keys: bool) -> ListingFlags {
    ListingFlags {
        infer_model_from_keys,
        return_wildcard_routes: false,
        groups: AccessGroupScope {
            include: false,
            only: false,
        },
    }
}

fn row_names(rows: &[ModelGroupInfoProxy]) -> Vec<String> {
    rows.iter().map(|row| row.model_group.clone()).collect()
}

fn wire(row: &ModelGroupInfoProxy) -> JsonObject {
    let text = serde_json::to_string(row).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn text_field(row: &JsonObject, field: &str) -> Option<String> {
    match row.get(field) {
        Some(Json::Text(value)) => Some(value.clone()),
        _ => None,
    }
}

fn assert_fields(row: &JsonObject, fields: &[&str], expected: &Json) {
    for field in fields {
        assert_eq!(row.get(*field), Some(expected), "field {field}");
    }
}

struct RecordingSource {
    windows: Mutex<Vec<i32>>,
    rows: Vec<ModelDeprecationInfo>,
}

impl DeprecationSource for RecordingSource {
    fn collect(&self, warn_within_days: i32) -> ModelDeprecationResponse {
        self.windows.lock().unwrap().push(warn_within_days);
        ModelDeprecationResponse {
            deprecated: Vec::new(),
            imminent: self.rows.clone(),
            upcoming: Vec::new(),
            warn_within_days,
            checked_at: chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).unwrap(),
        }
    }
}

fn source() -> RecordingSource {
    RecordingSource {
        windows: Mutex::new(Vec::new()),
        rows: vec![ModelDeprecationInfo {
            model_name: String::from("old-model"),
            litellm_model: Some(String::from("openai/old-model")),
            deprecation_date: chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            days_until_deprecation: -700,
            status: DeprecationStatus::Deprecated,
            litellm_provider: Some(String::from("openai")),
        }],
    }
}

#[test]
fn deprecation_alias_default30_negative_and_custom_window() {
    let recorded = source();
    let default = deprecations(&recorded, None);
    assert_eq!(default.warn_within_days, 30_i32);
    let negative = deprecations(&recorded, Some(-1_i32));
    assert_eq!(negative.warn_within_days, -1_i32);
    let custom = deprecations(&recorded, Some(7_i32));
    assert_eq!(custom.warn_within_days, 7_i32);
    assert_eq!(*recorded.windows.lock().unwrap(), [30_i32, -1_i32, 7_i32]);
}

#[test]
fn deprecation_route_no_extra_grant_filter() {
    let recorded = source();
    let response = deprecations(&recorded, None);
    assert_eq!(response.imminent, recorded.rows);
    assert_eq!(response.imminent[0].model_name, "old-model");
}

#[tokio::test]
async fn group_missing_router_or_models_empty() {
    let admin = key(Some(UserRole::ProxyAdmin), None);
    let empty = model_group_info(None, &admin, &request(None), &[])
        .await
        .unwrap();
    assert!(empty.is_empty());
    let ports = FakePorts::default();
    let rows = model_group_info(Some(&ports), &admin, &request(None), &[])
        .await
        .unwrap();
    assert!(rows.is_empty());
    assert!(
        !ports
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Metadata { .. }))
    );
}

#[tokio::test]
async fn admin_view_catalog_arguments() {
    let mut ports = empty_ports();
    ports.router_names = vec![String::from("alpha"), String::from("beta")];
    ports.catalog_models = vec![String::from("alpha")];
    ports.available = vec![String::from("unused")];
    ports.metadata.insert(String::from("alpha"), group("alpha"));
    let rows = model_group_info(
        Some(&ports),
        &key(Some(UserRole::ProxyAdminViewer), Some("team-a")),
        &request(None),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(row_names(&rows), ["alpha"]);
    let calls = ports.calls();
    assert_eq!(calls[0], Call::RouterNames);
    assert_eq!(
        calls[1],
        Call::Catalog {
            proxy_model_list: vec![String::from("alpha"), String::from("beta")],
            key_models: Vec::new(),
            team_models: Vec::new(),
            user_model: None,
            flags: listing_flags(true),
        }
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::Available { .. }))
    );
}

#[tokio::test]
async fn ordinary_caller_scope_arguments() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("alpha")];
    ports.metadata.insert(String::from("alpha"), group("alpha"));
    let rows = model_group_info(
        Some(&ports),
        &key(None, Some("team-a")),
        &GroupInfoRequest {
            model_group: None,
            user_model: None,
            infer_model_from_keys: false,
        },
        &[],
    )
    .await
    .unwrap();
    assert_eq!(row_names(&rows), ["alpha"]);
    let calls = ports.calls();
    assert_eq!(
        calls[0],
        Call::Available {
            user_model: None,
            team_id: None,
            flags: listing_flags(false),
        }
    );
    assert!(!calls.iter().any(|call| matches!(call, Call::RouterNames)));
}

#[tokio::test]
async fn undiscoverable_before_group_lookup() {
    let mut ports = empty_ports();
    ports.available = vec![
        String::from("alpha"),
        String::from("hidden"),
        String::from("gamma"),
    ];
    ports.undiscoverable.insert(String::from("hidden"));
    ports.metadata.extend([
        (String::from("alpha"), group("alpha")),
        (String::from("hidden"), group("hidden")),
        (String::from("gamma"), group("gamma")),
    ]);
    let rows = model_group_info(
        Some(&ports),
        &key(None, Some("team-a")),
        &request(None),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(row_names(&rows), ["alpha", "gamma"]);
    let calls = ports.calls();
    assert!(matches!(calls[0], Call::Available { .. }));
    let Call::Undiscoverable { names, team_id } = &calls[1] else {
        panic!("the second call is the discovery filter");
    };
    assert_eq!(names.as_slice(), ["alpha", "hidden", "gamma"]);
    assert_eq!(team_id.as_deref(), Some("team-a"));
    let looked_up: Vec<String> = calls
        .iter()
        .filter_map(|call| match call {
            Call::Metadata { model_group } => Some(model_group.clone()),
            Call::RouterNames
            | Call::Catalog { .. }
            | Call::Available { .. }
            | Call::Undiscoverable { .. }
            | Call::Hidden { .. } => None,
        })
        .collect();
    assert_eq!(looked_up, ["alpha", "gamma"]);
}

#[tokio::test]
async fn first_seen_dedup_and_exact_empty_filter() {
    let mut ports = empty_ports();
    ports.available = vec![
        String::from("alpha"),
        String::from("beta"),
        String::from("alpha"),
        String::from("gamma"),
    ];
    ports.metadata.extend([
        (String::from("alpha"), group("alpha")),
        (String::from("beta"), group("beta")),
        (String::from("gamma"), group("gamma")),
    ]);
    let all = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    assert_eq!(row_names(&all), ["alpha", "beta", "gamma"]);
    let empty = model_group_info(Some(&ports), &key(None, None), &request(Some("")), &[])
        .await
        .unwrap();
    assert!(empty.is_empty());
    let exact = model_group_info(Some(&ports), &key(None, None), &request(Some("beta")), &[])
        .await
        .unwrap();
    assert_eq!(row_names(&exact), ["beta"]);
}

#[tokio::test]
async fn missing_group_metadata_default_row() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("ghost")];
    let rows = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    let row = wire(&rows[0]);
    assert_eq!(text_field(&row, "model_group").as_deref(), Some("ghost"));
    assert_eq!(row.get("providers"), Some(&Json::List(Vec::new())));
    assert_eq!(text_field(&row, "mode").as_deref(), Some("chat"));
    assert_eq!(
        row.get("supported_openai_params"),
        Some(&Json::List(Vec::new()))
    );
    assert_fields(&row, &FALSE_DEFAULT_FIELDS, &Json::Bool(false));
    assert_fields(&row, &NULL_DEFAULT_FIELDS, &Json::Null);
}

#[tokio::test]
async fn metadata_costs_reach_the_row_as_floats() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("priced")];
    let mut info = group("priced");
    info.max_input_tokens = Some(Decimal::new(128_000_i64, 0_u32));
    info.input_cost_per_token = Some(Decimal::new(25_i64, 2_u32));
    ports.metadata.insert(String::from("priced"), info);
    let rows = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    let row = wire(&rows[0]);
    assert_eq!(
        row.get("max_input_tokens"),
        Some(&Json::Number(Number::from_f64(128_000.0_f64).unwrap()))
    );
    assert_eq!(
        row.get("input_cost_per_token"),
        Some(&Json::Number(Number::from_f64(0.25_f64).unwrap()))
    );
}

#[tokio::test]
async fn metadata_fields_replace_the_class_defaults() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("smart")];
    let mut info = group("smart");
    info.mode = None;
    info.supported_openai_params = None;
    info.capabilities = BTreeSet::from([
        Capability::ParallelFunctionCalling,
        Capability::Vision,
        Capability::FunctionCalling,
    ]);
    info.supports_fast_mode = true;
    ports.metadata.insert(String::from("smart"), info);
    let rows = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    let row = wire(&rows[0]);
    assert_eq!(
        row.get("providers"),
        Some(&Json::List(vec![Json::Text(String::from("openai"))]))
    );
    assert_eq!(
        row.get("supports_parallel_function_calling"),
        Some(&Json::Bool(true))
    );
    assert_eq!(row.get("supports_vision"), Some(&Json::Bool(true)));
    assert_eq!(
        row.get("supports_function_calling"),
        Some(&Json::Bool(true))
    );
    assert_eq!(row.get("supports_fast_mode"), Some(&Json::Bool(true)));
    assert_eq!(row.get("supports_web_search"), Some(&Json::Bool(false)));
    assert_eq!(row.get("supports_url_context"), Some(&Json::Bool(false)));
    assert_eq!(row.get("supports_reasoning"), Some(&Json::Bool(false)));
    assert_eq!(row.get("mode"), Some(&Json::Null));
    assert_eq!(row.get("supported_openai_params"), Some(&Json::Null));
}

const FALSE_DEFAULT_FIELDS: [&str; 8] = [
    "supports_parallel_function_calling",
    "supports_vision",
    "supports_web_search",
    "supports_url_context",
    "supports_reasoning",
    "supports_function_calling",
    "supports_fast_mode",
    "is_public_model_group",
];

const NULL_DEFAULT_FIELDS: [&str; 9] = [
    "max_input_tokens",
    "max_output_tokens",
    "input_cost_per_token",
    "output_cost_per_token",
    "input_cost_per_pixel",
    "configurable_clientside_auth_params",
    "health_status",
    "health_response_time",
    "health_checked_at",
];

#[tokio::test]
async fn public_group_marking_not_authorization() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("listed"), String::from("other")];
    ports.public = Some(vec![String::from("hidden"), String::from("listed")]);
    ports.metadata.extend([
        (String::from("listed"), group("listed")),
        (String::from("other"), group("other")),
        (String::from("hidden"), group("hidden")),
    ]);
    let rows = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    assert_eq!(row_names(&rows), ["listed", "other"]);
    let listed = wire(&rows[0]);
    let other = wire(&rows[1]);
    assert_eq!(listed.get("is_public_model_group"), Some(&Json::Bool(true)));
    assert_eq!(other.get("is_public_model_group"), Some(&Json::Bool(false)));
    assert_eq!(
        other.get("providers"),
        Some(&Json::List(vec![Json::Text(String::from("openai"))]))
    );
}

#[tokio::test]
async fn clientside_auth_params_keep_names_and_objects() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("alpha")];
    let mut info = group("alpha");
    info.clientside_auth = Some(vec![
        ClientsideAuth::Name(String::from("temperature")),
        ClientsideAuth::Item(JsonObject::from([(
            String::from("api_base"),
            Json::Text(String::from("https://example.test")),
        )])),
    ]);
    ports.metadata.insert(String::from("alpha"), info);
    let rows = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    let row = wire(&rows[0]);
    assert_eq!(
        row.get("configurable_clientside_auth_params"),
        Some(&Json::List(vec![
            Json::Text(String::from("temperature")),
            Json::Object(JsonObject::from([(
                String::from("api_base"),
                Json::Text(String::from("https://example.test")),
            )])),
        ]))
    );
}

#[tokio::test]
async fn callback_unique_public_names_original_group_objects() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("m1"), String::from("m2"), String::from("m3")];
    ports.hidden.insert(String::from("p1"));
    ports
        .translator
        .insert(String::from("m1"), String::from("p1"));
    ports
        .translator
        .insert(String::from("m2"), String::from("p1"));
    ports
        .translator
        .insert(String::from("m3"), String::from("p3"));
    ports.metadata.extend([
        (String::from("m1"), group("m1")),
        (String::from("m2"), group("m2")),
        (String::from("m3"), group("m3")),
    ]);
    let rows = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap();
    assert_eq!(row_names(&rows), ["m3"]);
    let hidden = ports
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::Hidden { public_names } => Some(public_names),
            Call::RouterNames
            | Call::Catalog { .. }
            | Call::Available { .. }
            | Call::Undiscoverable { .. }
            | Call::Metadata { .. } => None,
        })
        .unwrap();
    assert_eq!(hidden, ["p1", "p3"]);
}

#[tokio::test]
async fn dependency_errors_not_locally_wrapped() {
    let original: GroupInfoError<ResolutionError> =
        GroupInfoError::Lookup(LookupError::MalformedAlias {
            alias: String::from("alias-a"),
            field: "model",
        });
    let message = original.to_string();
    let mut ports = empty_ports();
    ports.available = vec![String::from("alpha")];
    ports.fail_metadata = true;
    let lookup_error = model_group_info(Some(&ports), &key(None, None), &request(None), &[])
        .await
        .unwrap_err();
    assert!(matches!(
        &lookup_error,
        DependencyError::Group(GroupInfoError::Lookup(LookupError::MalformedAlias {
            alias,
            field: "model",
        })) if alias == "alias-a"
    ));
    assert_eq!(lookup_error.to_string(), message);

    let listing = ModelListingError::NotAMember(NotAMember {
        team_id: String::from("team-a"),
    });
    let listing_message = listing.to_string();
    let mut listing_ports = empty_ports();
    listing_ports.available = vec![String::from("alpha")];
    listing_ports.fail_listing = true;
    let listing_error = model_group_info(
        Some(&listing_ports),
        &key(None, Some("team-a")),
        &request(None),
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(listing_error, DependencyError::Listing(_)));
    assert_eq!(listing_error.to_string(), listing_message);
}

#[tokio::test]
async fn authenticated_routes_no_database_writes() {
    let mut ports = empty_ports();
    ports.available = vec![String::from("alpha")];
    ports.metadata.insert(String::from("alpha"), group("alpha"));
    let _rows = model_group_info(
        Some(&ports),
        &key(None, Some("team-a")),
        &request(None),
        &[],
    )
    .await
    .unwrap();
    let _deprecations = deprecations(&source(), Some(3_i32));
    let calls = ports.calls();
    assert!(calls.iter().all(|call| matches!(
        call,
        Call::RouterNames
            | Call::Catalog { .. }
            | Call::Available { .. }
            | Call::Undiscoverable { .. }
            | Call::Metadata { .. }
            | Call::Hidden { .. }
    )));
    assert_eq!(calls.len(), 4);
}
