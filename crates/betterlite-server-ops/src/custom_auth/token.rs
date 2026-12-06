use std::collections::BTreeMap;

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_model_budgets::checks::ModelMaxBudget;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::resolved_key::view::VerificationTokenView;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::Expiry;
use secrecy::SecretString;

// the post checks read the token through its serde form and write the two fields the auth type keeps private
pub(crate) struct PostToken {
    fields: BTreeMap<String, JsonData>,
    view: VerificationTokenView,
}

impl PostToken {
    pub(crate) fn new(token: &UserAPIKeyAuth) -> Result<Self, AuthFailure> {
        let value = serde_json::to_value(token).map_err(encode_failure)?;
        let view: VerificationTokenView =
            serde_json::from_value(value.clone()).map_err(encode_failure)?;
        let JsonData::Object(fields) = serde_json::from_value(value).map_err(encode_failure)?
        else {
            return Err(not_an_object());
        };
        Ok(Self { fields, view })
    }

    #[must_use]
    pub(crate) const fn view(&self) -> &VerificationTokenView {
        &self.view
    }

    #[must_use]
    pub(crate) fn expires(&self) -> Option<&Expiry> {
        self.view.token.expires.as_ref()
    }

    #[must_use]
    pub(crate) fn token(&self) -> Option<&SecretString> {
        self.view.token.token.as_ref()
    }

    #[must_use]
    pub(crate) fn user_id(&self) -> Option<&str> {
        self.view.token.user_id.as_deref()
    }

    #[must_use]
    pub(crate) fn end_user_id(&self) -> Option<&str> {
        self.view.end_user_id.as_deref()
    }

    #[must_use]
    pub(crate) fn project_id(&self) -> Option<&str> {
        self.view.token.project_id.as_deref()
    }

    // a token always carries a dict here, and only a nonempty one is enforced
    #[must_use]
    pub(crate) fn key_model_max_budget(&self) -> &BTreeMap<String, JsonData> {
        &self.view.token.model_max_budget.0
    }

    #[must_use]
    pub(crate) fn end_user_model_max_budget(&self) -> Option<&ModelMaxBudget> {
        self.view
            .end_user_model_max_budget
            .as_ref()
            .map(|budget| &budget.0)
    }

    pub(crate) fn set_user_model_max_budget(&mut self, budget: Option<&ModelMaxBudget>) {
        let encoded = budget.map_or(JsonData::Null, |budget| JsonData::Object(budget.clone()));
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
    pub(crate) fn rebuild(&self) -> Result<UserAPIKeyAuth, AuthFailure> {
        UserAPIKeyAuth::construct(AuthInput::Dict(self.fields.clone())).map_err(|error| {
            AuthFailure::Other {
                message: error.to_string(),
                param: None,
            }
        })
    }
}

fn encode_failure(source: serde_json::Error) -> AuthFailure {
    AuthFailure::Other {
        message: source.to_string(),
        param: None,
    }
}

fn not_an_object() -> AuthFailure {
    AuthFailure::Other {
        message: "the custom auth token is not a JSON object".to_owned(),
        param: None,
    }
}
