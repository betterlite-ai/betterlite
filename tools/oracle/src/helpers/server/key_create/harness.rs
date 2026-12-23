use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_management::key_events::types::{GeneratedEvent, KeyEventCaller};
use betterlite_server_management::key_limit_policy::request::KeyLimitRequest;
use betterlite_server_ops::key_create::effects::{CreateEvents, KeyCreateEffects, SoftBudget};
use betterlite_server_ops::key_create::error::KeyCreateError;
use betterlite_server_ops::key_persistence::Row;
use betterlite_server_ops::key_persistence::input::GenerateKeyInput;

use super::outcome::{EffectOut, InsertOut, amount_json, insert_of, row_of};

// litellm/constants.py MINIMUM_CUSTOM_KEY_LENGTH, which the oracle Python reads from the same constant
pub(super) const MINIMUM_CUSTOM_KEY_LENGTH: i64 = 16;

pub(super) struct Fixture {
    fail: Option<String>,
    memberships: Vec<String>,
    organization: Option<OrganizationTable>,
    effects: Mutex<Vec<EffectOut>>,
    insert: Mutex<Option<InsertOut>>,
}

impl Fixture {
    pub(super) fn new(call: &super::Call) -> Self {
        Self {
            fail: call.fail.clone(),
            memberships: call.memberships.clone(),
            organization: call.organization.clone(),
            effects: Mutex::new(Vec::new()),
            insert: Mutex::new(None),
        }
    }

    pub(super) fn effects(&self) -> Vec<EffectOut> {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn insert(&self) -> Option<InsertOut> {
        self.insert
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, kind: &str, fields: JsonData) {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(EffectOut {
                kind: kind.to_owned(),
                fields,
            });
    }

    fn failing(&self, kind: &str, message: &str) -> Result<(), KeyCreateError> {
        if self.fail.as_deref() == Some(kind) {
            return Err(KeyCreateError::http(500, message.to_owned()));
        }
        Ok(())
    }
}

#[async_trait]
impl KeyCreateEffects for Fixture {
    fn has_database(&self) -> bool {
        true
    }

    async fn end_user_budget(&self, _requested: Option<&str>) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn output_token_estimates(
        &self,
        _data: &GenerateKeyRequest,
    ) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn batch_limits(&self, _data: &GenerateKeyRequest) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn service_account_team(&self) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn custom_policy(&self, _data: &GenerateKeyRequest) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn create_soft_budget(
        &self,
        budget: SoftBudget<'_>,
    ) -> Result<Option<String>, KeyCreateError> {
        self.failing("budget", "budget create failed")?;
        let mut fields = BTreeMap::new();
        fields.insert(
            "soft_budget".to_owned(),
            amount_json(Some(budget.soft_budget)),
        );
        fields.insert(
            "model_max_budget".to_owned(),
            JsonData::Object(budget.model_max_budget.clone()),
        );
        if let Some(actor) = budget.created_by {
            fields.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
            fields.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
        }
        self.record("budget_create", JsonData::Object(fields));
        Ok(Some("budget-created".to_owned()))
    }

    async fn validate_resources(
        &self,
        _permission: Option<&mut JsonData>,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
    ) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), KeyCreateError> {
        let Some(value) = fields.get("object_permission").cloned() else {
            return Ok(());
        };
        let JsonData::Object(permission) = value else {
            fields.remove("object_permission");
            return Ok(());
        };
        let clean = clean_permission(permission);
        self.failing("permission", "permission create failed")?;
        self.record("permission_create", JsonData::Object(clean));
        fields.insert(
            "object_permission_id".to_owned(),
            JsonData::String("permission-created".to_owned()),
        );
        fields.remove("object_permission");
        Ok(())
    }

    async fn unique_alias(&self, alias: Option<&str>) -> Result<(), KeyCreateError> {
        let Some(found) = alias else {
            return Ok(());
        };
        let mut fields = BTreeMap::new();
        fields.insert("key_alias".to_owned(), JsonData::String(found.to_owned()));
        self.record("alias_lookup", JsonData::Object(fields));
        Ok(())
    }

    async fn validate_org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), KeyCreateError> {
        let Some(user_id) = caller_user_id else {
            return Err(KeyCreateError::text(
                403,
                "Cannot assign a key to an organization without a user_id on the caller's token"
                    .to_owned(),
            ));
        };
        let mut fields = BTreeMap::new();
        fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
        self.record("membership_lookup", JsonData::Object(fields));
        if !self
            .memberships
            .iter()
            .any(|member| member == organization_id)
        {
            return Err(KeyCreateError::text(
                403,
                format!("Caller is not a member of organization_id={organization_id}"),
            ));
        }
        Ok(())
    }

    async fn load_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, KeyCreateError> {
        let mut fields = BTreeMap::new();
        fields.insert(
            "organization_id".to_owned(),
            JsonData::String(organization_id.to_owned()),
        );
        self.record("org_lookup", JsonData::Object(fields));
        Ok(self.organization.clone())
    }

    async fn org_limits(
        &self,
        _organization: &OrganizationTable,
        _request: &KeyLimitRequest,
    ) -> Result<(), KeyCreateError> {
        Ok(())
    }

    async fn persist(&self, input: &GenerateKeyInput) -> Result<Row, KeyCreateError> {
        self.failing("key", "key insert failed")?;
        *self.insert.lock().unwrap_or_else(PoisonError::into_inner) = Some(insert_of(input));
        Ok(row_of(input))
    }
}

pub(super) struct NoEvents;

impl CreateEvents for NoEvents {
    fn schedule_generated(
        &self,
        _event: GeneratedEvent,
        _caller: KeyEventCaller,
        _changed_by: Option<&str>,
    ) {
    }
}

fn clean_permission(permission: BTreeMap<String, JsonData>) -> BTreeMap<String, JsonData> {
    let mut clean = BTreeMap::new();
    for (name, value) in permission {
        if name != "object_permission_id" && !matches!(value, JsonData::Null) {
            clean.insert(name, value);
        }
    }
    clean
}
