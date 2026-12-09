use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Uri, header};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::member_request_contracts::members::TeamMemberAddRequest;
use betterlite_server_management::team_member_bulk::ports::{
    AddedMembers, BulkMemberAdd, UserIdentity,
};
use betterlite_server_management::team_member_writes::error::{InternalFailure, MemberWriteError};
use tower::ServiceExt as _;

const MEMBER_ADD_PATH: &str = "/team/member_add";
const CONTENT_TYPE_JSON: &str = "application/json";
const USERS_SQL: &str =
    "SELECT \"user_id\", \"user_email\" FROM \"LiteLLM_UserTable\" ORDER BY \"created_at\" DESC";
// to_bytes needs a bound; 64 MiB is far past any team_member_add response
const RESPONSE_LIMIT: usize = 67_108_864;

// bulk_team_member_add delegates to the mounted team_member_add route, the way LiteLLM calls that function.
pub(super) struct MemberAddCall {
    pub(super) store: Arc<PostgresStore>,
    pub(super) router: Router,
}

#[async_trait]
impl BulkMemberAdd for MemberAddCall {
    async fn all_users(&self) -> Result<Vec<UserIdentity>, MemberWriteError> {
        let client = self.store.session().await?;
        let rows = client
            .query(USERS_SQL, &[])
            .await
            .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        rows.iter()
            .map(|row| {
                let user_id: String = row
                    .try_get(0)
                    .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
                let user_email: Option<String> = row
                    .try_get(1)
                    .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
                Ok(UserIdentity {
                    user_id,
                    user_email,
                })
            })
            .collect()
    }

    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<AddedMembers, MemberWriteError> {
        let body = serde_json::to_vec(request).map_err(InternalFailure::from)?;
        let mut inner = Request::new(Body::from(body));
        *inner.method_mut() = Method::POST;
        *inner.uri_mut() = Uri::from_static(MEMBER_ADD_PATH);
        inner.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_JSON),
        );
        inner.extensions_mut().insert(auth.clone());
        let response = match self.router.clone().oneshot(inner).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), RESPONSE_LIMIT)
            .await
            .map_err(|_| MemberWriteError::Detail {
                status: 500_u16,
                message: String::from("the team member add response cannot be read"),
            })?;
        if !status.is_success() {
            return Err(MemberWriteError::Detail {
                status: status.as_u16(),
                message: inner_message(&body),
            });
        }
        let document: BTreeMap<String, JsonData> =
            serde_json::from_slice(&body).map_err(InternalFailure::from)?;
        let updated_users = rows(&document, "updated_users");
        let updated_team_memberships = rows(&document, "updated_team_memberships");
        Ok(AddedMembers {
            updated_team: document,
            updated_users,
            updated_team_memberships,
        })
    }
}

// The inner route's envelope keeps the message team_member_add raised, for the failed result's error.
pub(super) fn inner_message(body: &[u8]) -> String {
    let decoded = match serde_json::from_slice::<JsonData>(body) {
        Ok(JsonData::Object(fields)) => message_of(&fields),
        Ok(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_),
        )
        | Err(_) => None,
    };
    match decoded {
        Some(message) => message,
        None => String::from_utf8(body.to_vec()).unwrap_or_default(),
    }
}

pub(super) fn message_of(fields: &BTreeMap<String, JsonData>) -> Option<String> {
    if let Some(detail) = fields.get("detail") {
        return match detail {
            JsonData::String(text) => Some(text.clone()),
            JsonData::Object(inner) => {
                text_of(inner, "error").or_else(|| text_of(inner, "message"))
            }
            JsonData::Null | JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) => None,
        };
    }
    match fields.get("error") {
        Some(JsonData::Object(error)) => text_of(error, "message"),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_),
        )
        | None => None,
    }
}

pub(super) fn text_of(fields: &BTreeMap<String, JsonData>, name: &str) -> Option<String> {
    match fields.get(name) {
        Some(JsonData::String(text)) => Some(text.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

// The model dump's two expanded arrays, each entry kept as the object the route serialized.
pub(super) fn rows(
    fields: &BTreeMap<String, JsonData>,
    name: &str,
) -> Vec<BTreeMap<String, JsonData>> {
    match fields.get(name) {
        Some(JsonData::Array(entries)) => entries
            .iter()
            .filter_map(|entry| match entry {
                JsonData::Object(object) => Some(object.clone()),
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::String(_)
                | JsonData::Array(_) => None,
            })
            .collect(),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Object(_),
        )
        | None => Vec::new(),
    }
}
