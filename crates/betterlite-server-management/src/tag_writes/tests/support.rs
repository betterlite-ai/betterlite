use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use chrono::NaiveDateTime;

use crate::tag_writes::decode::decode_tag_request;
use crate::tag_writes::error::TagWriteError;
use crate::tag_writes::ports::{
    BudgetHandoff, DeploymentLookup, TagCacheEviction, TagDeployment, TagStore,
};
use crate::tag_writes::records::{TagRecord, TagRequest};

// Every port the service calls records into one list, so a test sees the cross-port order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    Find(String),
    Budget(Option<String>, bool),
    ModelNames(Vec<String>),
    Create(BTreeMap<String, JsonData>),
    Update(String, BTreeMap<String, JsonData>),
    Delete(String),
    Evict(Vec<String>),
    Deployments(String),
    ModelParams(String),
    StoreParams(String, JsonData),
}

#[derive(Default)]
struct State {
    events: Vec<Event>,
    tags: BTreeMap<String, TagRecord>,
    names: BTreeMap<String, String>,
    params: BTreeMap<String, JsonData>,
    deployments: BTreeMap<String, Vec<String>>,
    budget: Option<String>,
    budget_error: Option<String>,
    model_names_error: bool,
    update_missing: bool,
    delete_result: bool,
}

// One fake behind all four ports: the tag store, the cache, the deployment lookup and the budget handoff.
pub(crate) struct Fake {
    state: Mutex<State>,
}

impl Fake {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub(crate) fn with_tag(&self, record: TagRecord) {
        self.lock().tags.insert(record.tag_name.clone(), record);
    }

    pub(crate) fn with_budget(&self, budget_id: &str) {
        self.lock().budget = Some(budget_id.to_owned());
    }

    pub(crate) fn with_budget_error(&self, detail: &str) {
        self.lock().budget_error = Some(detail.to_owned());
    }

    pub(crate) fn with_names(&self, names: &[(&str, &str)]) {
        let mut state = self.lock();
        for (model_id, model_name) in names {
            state
                .names
                .insert((*model_id).to_owned(), (*model_name).to_owned());
        }
    }

    pub(crate) fn with_model_names_error(&self) {
        self.lock().model_names_error = true;
    }

    pub(crate) fn with_params(&self, model_id: &str, params: JsonData) {
        self.lock().params.insert(model_id.to_owned(), params);
    }

    pub(crate) fn with_deployment(&self, model: &str, deployments: &[&str]) {
        let mut state = self.lock();
        state.deployments.insert(
            model.to_owned(),
            deployments.iter().map(|id| (*id).to_owned()).collect(),
        );
    }

    pub(crate) fn with_update_missing(&self) {
        self.lock().update_missing = true;
    }

    pub(crate) fn with_delete_result(&self, deleted: bool) {
        self.lock().delete_result = deleted;
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        self.lock().events.clone()
    }

    pub(crate) fn tag(&self, name: &str) -> Option<TagRecord> {
        self.lock().tags.get(name).cloned()
    }
}

#[async_trait]
impl TagStore for Fake {
    async fn find_tag(&self, name: &str) -> Result<Option<TagRecord>, TagWriteError> {
        let mut state = self.lock();
        state.events.push(Event::Find(name.to_owned()));
        Ok(state.tags.get(name).cloned())
    }

    async fn create_tag(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<TagRecord, TagWriteError> {
        let mut state = self.lock();
        state.events.push(Event::Create(data.clone()));
        let Some(JsonData::String(name)) = data.get("tag_name") else {
            panic!("the stored tag needs a name");
        };
        let record = row_from_create(name, &data);
        state.tags.insert(name.clone(), record.clone());
        Ok(record)
    }

    async fn update_tag(
        &self,
        name: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<Option<TagRecord>, TagWriteError> {
        let mut state = self.lock();
        state
            .events
            .push(Event::Update(name.to_owned(), data.clone()));
        if state.update_missing {
            return Ok(None);
        }
        let Some(record) = state.tags.get_mut(name) else {
            return Ok(None);
        };
        if let Some(value) = data.get("description") {
            record.description = if let JsonData::String(text) = value {
                Some(text.clone())
            } else {
                None
            };
        }
        if let Some(JsonData::Array(items)) = data.get("models") {
            record.models = Some(
                items
                    .iter()
                    .filter_map(|item| match item {
                        JsonData::String(text) => Some(text.clone()),
                        JsonData::Null
                        | JsonData::Bool(_)
                        | JsonData::Number(_)
                        | JsonData::Array(_)
                        | JsonData::Object(_) => None,
                    })
                    .collect(),
            );
        }
        if let Some(JsonData::String(budget_id)) = data.get("budget_id") {
            record.budget_id = Some(budget_id.clone());
        } else if data.contains_key("budget_id") {
            record.budget_id = None;
        }
        Ok(Some(record.clone()))
    }

    async fn delete_tag(&self, name: &str) -> Result<bool, TagWriteError> {
        let mut state = self.lock();
        state.events.push(Event::Delete(name.to_owned()));
        if !state.delete_result {
            return Ok(false);
        }
        state.tags.remove(name);
        Ok(true)
    }

    async fn model_names(
        &self,
        model_ids: &[String],
    ) -> Result<BTreeMap<String, String>, TagWriteError> {
        let mut state = self.lock();
        state.events.push(Event::ModelNames(model_ids.to_vec()));
        if state.model_names_error {
            return Err(TagWriteError {
                detail: String::from("the model names could not be read"),
            });
        }
        let mut found = BTreeMap::new();
        for model_id in model_ids {
            if let Some(model_name) = state.names.get(model_id) {
                found.insert(model_id.clone(), model_name.clone());
            }
        }
        Ok(found)
    }

    async fn model_params(&self, model_id: &str) -> Result<Option<JsonData>, TagWriteError> {
        let mut state = self.lock();
        state.events.push(Event::ModelParams(model_id.to_owned()));
        Ok(state.params.get(model_id).cloned())
    }

    async fn store_model_params(
        &self,
        model_id: &str,
        params: JsonData,
    ) -> Result<(), TagWriteError> {
        let mut state = self.lock();
        state
            .events
            .push(Event::StoreParams(model_id.to_owned(), params.clone()));
        state.params.insert(model_id.to_owned(), params);
        Ok(())
    }
}

#[async_trait]
impl TagCacheEviction for Fake {
    async fn evict(&self, cache_keys: &[String]) {
        self.lock().events.push(Event::Evict(cache_keys.to_vec()));
    }
}

impl DeploymentLookup for Fake {
    fn deployments_by_model(&self, model: &str) -> Vec<TagDeployment> {
        let mut state = self.lock();
        state.events.push(Event::Deployments(model.to_owned()));
        state.deployments.get(model).map_or_else(Vec::new, |ids| {
            ids.iter()
                .map(|id| TagDeployment {
                    model_id: id.clone(),
                })
                .collect()
        })
    }
}

#[async_trait]
impl BudgetHandoff for Fake {
    async fn budget_for_tag(
        &self,
        _request: &TagRequest,
        existing_budget_id: Option<&str>,
        budget_duration_cleared: bool,
    ) -> Result<Option<String>, TagWriteError> {
        let mut state = self.lock();
        state.events.push(Event::Budget(
            existing_budget_id.map(str::to_owned),
            budget_duration_cleared,
        ));
        if let Some(detail) = &state.budget_error {
            return Err(TagWriteError {
                detail: detail.clone(),
            });
        }
        Ok(state.budget.clone())
    }
}

pub(crate) fn request(text: &str) -> TagRequest {
    decode_tag_request(text.as_bytes()).unwrap()
}

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn record(name: &str) -> TagRecord {
    TagRecord {
        tag_name: name.to_owned(),
        description: None,
        models: None,
        budget_id: None,
        created_at: Timestamp::Naive(naive("2026-01-01T00:00:00")),
        updated_at: Timestamp::Naive(naive("2026-01-01T00:00:00")),
        created_by: None,
    }
}

fn naive(text: &str) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").unwrap()
}

fn row_from_create(name: &str, data: &BTreeMap<String, JsonData>) -> TagRecord {
    TagRecord {
        tag_name: name.to_owned(),
        description: match data.get("description") {
            Some(JsonData::String(text)) => Some(text.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => None,
        },
        models: match data.get("models") {
            Some(JsonData::Array(items)) => Some(
                items
                    .iter()
                    .filter_map(|item| match item {
                        JsonData::String(text) => Some(text.clone()),
                        JsonData::Null
                        | JsonData::Bool(_)
                        | JsonData::Number(_)
                        | JsonData::Array(_)
                        | JsonData::Object(_) => None,
                    })
                    .collect(),
            ),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::String(_)
                | JsonData::Object(_),
            )
            | None => None,
        },
        budget_id: match data.get("budget_id") {
            Some(JsonData::String(budget_id)) => Some(budget_id.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => None,
        },
        created_at: Timestamp::Naive(naive("2026-01-01T00:00:00")),
        updated_at: Timestamp::Naive(naive("2026-01-01T00:00:00")),
        created_by: match data.get("created_by") {
            Some(JsonData::String(created_by)) => Some(created_by.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => None,
        },
    }
}

fn create_payload(event: &Event) -> Option<&BTreeMap<String, JsonData>> {
    if let Event::Create(data) = event {
        Some(data)
    } else {
        None
    }
}

pub(crate) fn created(events: &[Event]) -> BTreeMap<String, JsonData> {
    events
        .iter()
        .find_map(create_payload)
        .cloned()
        .expect("the test expected a create event")
}

pub(crate) fn updated(events: &[Event]) -> BTreeMap<String, JsonData> {
    for event in events {
        if let Event::Update(_, data) = event {
            return data.clone();
        }
    }
    panic!("the test expected an update event");
}

pub(crate) fn stored(events: &[Event]) -> JsonData {
    for event in events {
        if let Event::StoreParams(_, params) = event {
            return params.clone();
        }
    }
    panic!("the test expected a store_model_params event");
}
