use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use chrono::{NaiveDate, NaiveDateTime};
use rust_decimal::Decimal;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::spend::activity::deployments::{
    DeploymentProviders, LiveDeployments, ProviderResolution,
};
use crate::spend::activity::rows::{ActivityRow, ModelActivityRow, ProviderSpendRow};
use crate::spend::activity::store::{
    ActivityScope, ActivityState, ActivityStore, ActivityStoreError, ActivityWindow,
};

pub(super) struct FakeStore {
    pub(super) activity: Option<Vec<ActivityRow>>,
    pub(super) model_activity: Option<Vec<ModelActivityRow>>,
    pub(super) provider_spend: Option<Vec<ProviderSpendRow>>,
    pub(super) failure: bool,
    pub(super) calls: Mutex<Vec<String>>,
}

pub(super) fn store(
    activity: Option<Vec<ActivityRow>>,
    model_activity: Option<Vec<ModelActivityRow>>,
    provider_spend: Option<Vec<ProviderSpendRow>>,
) -> Arc<FakeStore> {
    Arc::new(FakeStore {
        activity,
        model_activity,
        provider_spend,
        failure: false,
        calls: Mutex::new(Vec::new()),
    })
}

pub(super) fn failing_store() -> Arc<FakeStore> {
    Arc::new(FakeStore {
        activity: None,
        model_activity: None,
        provider_spend: None,
        failure: true,
        calls: Mutex::new(Vec::new()),
    })
}

impl FakeStore {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: String) -> Result<(), ActivityStoreError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        if self.failure {
            return Err(ActivityStoreError::Database(DbError::NoDbConnected));
        }
        Ok(())
    }
}

fn describe(name: &str, scope: &ActivityScope, window: &ActivityWindow) -> String {
    let scope_text = match scope {
        ActivityScope::Global => String::from("global"),
        ActivityScope::User(user_id) => format!("user({user_id})"),
    };
    format!(
        "{name}({scope_text}@{},@{})",
        window.start.to_rfc3339(),
        window.end.to_rfc3339()
    )
}

#[async_trait]
impl ActivityStore for FakeStore {
    async fn activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ActivityRow>>, ActivityStoreError> {
        self.record(describe("activity", scope, window))?;
        Ok(self.activity.clone())
    }

    async fn model_activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ModelActivityRow>>, ActivityStoreError> {
        self.record(describe("model_activity", scope, window))?;
        Ok(self.model_activity.clone())
    }

    async fn provider_spend(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ProviderSpendRow>>, ActivityStoreError> {
        self.record(describe("provider_spend", scope, window))?;
        Ok(self.provider_spend.clone())
    }
}

pub(super) struct FakeDeployments {
    pub(super) providers: BTreeMap<String, String>,
    pub(super) failure: bool,
    pub(super) calls: Mutex<Vec<String>>,
}

pub(super) fn deployments(entries: &[(&str, &str)]) -> Arc<FakeDeployments> {
    Arc::new(FakeDeployments {
        providers: entries
            .iter()
            .map(|(model_id, provider)| ((*model_id).to_owned(), (*provider).to_owned()))
            .collect(),
        failure: false,
        calls: Mutex::new(Vec::new()),
    })
}

pub(super) fn failing_deployments() -> Arc<FakeDeployments> {
    Arc::new(FakeDeployments {
        providers: BTreeMap::new(),
        failure: true,
        calls: Mutex::new(Vec::new()),
    })
}

impl FakeDeployments {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DeploymentProviders for FakeDeployments {
    fn provider_for(&self, model_id: &str) -> Result<Option<String>, LookupError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model_id.to_owned());
        if self.failure {
            return Err(LookupError::InvalidRow { index: 0 });
        }
        Ok(self.providers.get(model_id).cloned())
    }
}

pub(super) fn state(
    store: Option<&Arc<FakeStore>>,
    deployments: Option<&Arc<FakeDeployments>>,
) -> ActivityState {
    let store_port: Option<Arc<dyn ActivityStore>> = store.map(|fake| {
        let shared: Arc<dyn ActivityStore> = Arc::<FakeStore>::clone(fake);
        shared
    });
    let deployments_port: Option<Arc<dyn DeploymentProviders>> = deployments.map(|fake| {
        let shared: Arc<dyn DeploymentProviders> = Arc::<FakeDeployments>::clone(fake);
        shared
    });
    ActivityState {
        store: store_port,
        deployments: deployments_port,
    }
}

fn principal(subject: &str, roles: Vec<Role>, user_id: Option<&str>) -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: subject.to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: user_id.map(|id| UserIdentity {
            id: id.to_owned(),
            external_id: None,
            user_name: None,
            email: None,
            display_name: None,
        }),
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles,
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key: SourceKey(None),
    }
}

pub(super) fn master_key() -> Principal {
    master_caller().principal
}

pub(super) fn admin() -> Principal {
    principal("virtual-key", vec![Role::PlatformAdmin], None)
}

pub(super) fn admin_viewer() -> Principal {
    principal("virtual-key", vec![Role::PlatformViewer], None)
}

pub(super) fn org_admin() -> Principal {
    principal("virtual-key", vec![Role::OrgAdmin], None)
}

pub(super) fn internal(user_id: &str) -> Principal {
    principal("virtual-key", Vec::new(), Some(user_id))
}

pub(super) fn internal_without_user() -> Principal {
    principal("virtual-key", Vec::new(), None)
}

pub(super) fn key_principal(fields: &str) -> Principal {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap();
    let mut holder = principal("virtual-key", Vec::new(), None);
    holder.source_key = SourceKey(Some(key));
    holder
}

pub(super) fn midnight(month: u32, day_of_month: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2024, month, day_of_month)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}

pub(super) fn activity_row(
    date: NaiveDateTime,
    api_requests: i64,
    total_tokens: i64,
) -> ActivityRow {
    ActivityRow {
        date,
        api_requests,
        total_tokens,
    }
}

pub(super) fn model_row(
    model: Option<&str>,
    date: NaiveDateTime,
    api_requests: i64,
    total_tokens: i64,
) -> ModelActivityRow {
    ModelActivityRow {
        model_group: model.map(str::to_owned),
        date,
        api_requests,
        total_tokens,
    }
}

pub(super) fn spend_row(model_id: &str, spend: &str) -> ProviderSpendRow {
    ProviderSpendRow {
        model_id: model_id.to_owned(),
        spend: decimal(spend),
    }
}

pub(super) fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

pub(super) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(super) fn deployment_spec(id: &str, entries: &[(&str, Json)]) -> DeploymentSpec {
    let litellm_params: JsonObject = entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    DeploymentSpec {
        model_name: String::from("group"),
        litellm_params,
        model_info: JsonObject::from([(String::from("id"), Json::Text(id.to_owned()))]),
        extra: JsonObject::new(),
    }
}

pub(super) fn provider_resolution() -> ProviderResolution {
    ProviderResolution {
        catalog: BundledCatalog::default().get(),
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    }
}

pub(super) fn live(selection: ProxySelection, specs: Vec<DeploymentSpec>) -> LiveDeployments {
    let mut catalog = DeploymentCatalog::default();
    for spec in specs {
        catalog.push(spec);
    }
    LiveDeployments {
        catalog: CatalogHandle::from_pointee(catalog),
        resolution: provider_resolution(),
        selection,
    }
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) body: Vec<u8>,
}

impl Reply {
    pub(super) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    pub(super) fn decode<T>(&self) -> T
    where
        T: for<'de> Deserialize<'de>,
    {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub(super) async fn call(uri: &str, identity: Option<&Principal>, state: ActivityState) -> Reply {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    if let Some(holder) = identity {
        request.extensions_mut().insert(AuthContext {
            principal: holder.clone(),
        });
    }
    let response = super::super::routes(state).oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply { status, body }
}
