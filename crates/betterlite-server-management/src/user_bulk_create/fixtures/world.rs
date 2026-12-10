use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate};
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;
use tracing::instrument::WithSubscriber as _;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::bulk_user_write::contracts::UserCreateData;
use crate::user_contracts::bulk_new::BulkNewUserItem;

use super::context::Context;
use super::types::{Answer, FixtureError, Input, Step, Warning};
use super::warnings::Warnings;

#[derive(Default)]
pub struct State {
    pub events: Vec<String>,
    pub keys: Vec<BTreeMap<String, JsonData>>,
    pub persisted: BTreeMap<String, UserCreateData>,
    pub warnings: Vec<Warning>,
    pub permissions: Vec<String>,
    pub active: usize,
    pub peak: usize,
    pub next_id: u128,
}

pub struct World {
    pub input: Input,
    pub state: Arc<Mutex<State>>,
    pub database: Option<PostgresStore>,
}

impl World {
    pub fn record(&self, event: String, step: Step, id: &str) -> Result<(), FixtureError> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .push(event);
        if self
            .input
            .failures
            .get(&step)
            .is_some_and(|ids| ids.iter().any(|entry| entry == id))
        {
            return Err(self
                .input
                .http_error
                .as_ref()
                .map_or(FixtureError::Injected { step }, |detail| {
                    FixtureError::Http(detail.clone())
                }));
        }
        Ok(())
    }

    pub async fn run(&self) -> Result<Answer, FixtureError> {
        let fields = BTreeMap::from([
            ("user_id".to_owned(), JsonData::String("caller".to_owned())),
            (
                "user_role".to_owned(),
                self.input
                    .caller_role
                    .map_or(JsonData::Null, |role| JsonData::String(role.to_string())),
            ),
        ]);
        let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
        let users = self
            .input
            .users
            .iter()
            .map(|value| {
                let document = serde_json::to_value(value)?;
                BulkNewUserItem::from_value(&document).map_err(FixtureError::Request)
            })
            .collect::<Result<Vec<_>, FixtureError>>()?;
        let subscriber = tracing_subscriber::registry().with(Warnings {
            state: Arc::clone(&self.state),
        });
        self.execute(&caller, &users)
            .with_subscriber(subscriber)
            .await
    }

    async fn execute(
        &self,
        caller: &UserAPIKeyAuth,
        users: &[BulkNewUserItem],
    ) -> Result<Answer, FixtureError> {
        let context = Context::new(self)?;
        let service = context.service(self, caller);
        let (response, failure) = match service.create(users).await {
            Ok(response) => (Some(response), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(Answer {
            response,
            failure,
            events: state.events.clone(),
            key_fields: state.keys.clone(),
            persisted: state.persisted.keys().cloned().collect(),
            warnings: state.warnings.clone(),
            peak_keys: state.peak,
        })
    }
}

pub struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

#[derive(Clone)]
pub struct RecordingGauge {
    pub state: Arc<Mutex<State>>,
}

impl Collector for RecordingGauge {
    fn labels(&self, _labels: &[(&str, &str)]) -> Self {
        self.clone()
    }
    fn update(&self, _update: MetricUpdate) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .push("metric".to_owned());
    }
}
