use std::collections::BTreeMap;

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_model_budgets::checks::ModelMaxBudget;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::resolved_key::view::VerificationTokenView;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;

use super::Failure;

// the post checks read the token through its serde form and write the two fields the auth type keeps private
pub(crate) struct PostToken {
    fields: BTreeMap<String, JsonData>,
    pub(crate) view: VerificationTokenView,
}

impl PostToken {
    pub(crate) fn new(token: &UserAPIKeyAuth) -> Result<Self, Failure> {
        let mut value = serde_json::to_value(token).map_err(|error| encode_failure(&error))?;
        let Some(object) = value.as_object_mut() else {
            return Err(Box::new(not_an_object()));
        };
        // the flattened token decodes through serde's buffered Content, where a null reaches a visitor that rejects it, and LiteLLM reads null as the field's default
        object.retain(|_, field| !field.is_null());
        let view: VerificationTokenView =
            serde_json::from_value(value.clone()).map_err(|error| encode_failure(&error))?;
        let JsonData::Object(fields) =
            serde_json::from_value(value).map_err(|error| encode_failure(&error))?
        else {
            return Err(Box::new(not_an_object()));
        };
        Ok(Self { fields, view })
    }

    #[must_use]
    pub(crate) fn end_user_model_max_budget(&self) -> Option<&ModelMaxBudget> {
        self.view
            .end_user_model_max_budget
            .as_ref()
            .map(|budget| &budget.0)
    }

    pub(crate) fn set_user_model_max_budget(&mut self, budget: Option<&ModelMaxBudget>) {
        let encoded = budget.map_or(JsonData::Null, |limits| JsonData::Object(limits.clone()));
        self.fields
            .insert("user_model_max_budget".to_owned(), encoded);
    }

    pub(crate) fn set_project(&mut self, metadata: Option<&Payload>, alias: Option<&str>) {
        let encoded = metadata.map_or(JsonData::Null, |payload| {
            JsonData::Object(payload.0.clone())
        });
        self.fields.insert("project_metadata".to_owned(), encoded);
        let encoded_alias = alias.map_or(JsonData::Null, |text| JsonData::String(text.to_owned()));
        self.fields
            .insert("project_alias".to_owned(), encoded_alias);
    }

    // rebuilding rehashes an already hashed api_key, which is the stable representation
    pub(crate) fn rebuild(&self) -> Result<UserAPIKeyAuth, Failure> {
        UserAPIKeyAuth::construct(AuthInput::Dict(self.fields.clone())).map_err(|error| {
            Box::new(AuthFailure::Other {
                message: error.to_string(),
                param: None,
            })
        })
    }
}

// a token always serializes to an object, so no test reaches these two mappings
#[cfg_attr(test, mutants::skip)]
fn encode_failure(source: &serde_json::Error) -> AuthFailure {
    AuthFailure::Other {
        message: source.to_string(),
        param: None,
    }
}

#[cfg_attr(test, mutants::skip)]
fn not_an_object() -> AuthFailure {
    AuthFailure::Other {
        message: "the custom auth token is not a JSON object".to_owned(),
        param: None,
    }
}
