use serde::Serialize;

use super::FilteredUser;
use super::error::UserSearchError;
use super::outage;

// ui_view_users' answer: the model list, or the body the raised exception would render.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResponse {
    pub status: u16,
    pub body: SearchBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SearchBody {
    Users(Vec<FilteredUser>),
    Detail { detail: String },
    DetailError { detail: DetailError },
    Proxy { error: ProxyError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetailError {
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProxyError {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: &'static str,
    pub param: &'static str,
    pub code: &'static str,
}

// The except clauses of ui_view_users, in order: HTTPException re-raised, outage 503, everything else 500.
#[must_use]
pub fn answer(result: Result<Vec<FilteredUser>, UserSearchError>) -> SearchResponse {
    match result {
        Ok(users) => SearchResponse {
            status: 200,
            body: SearchBody::Users(users),
        },
        Err(UserSearchError::DatabaseNotConnected) => SearchResponse {
            status: 500,
            body: SearchBody::DetailError {
                detail: DetailError {
                    error: String::from("No db connected"),
                },
            },
        },
        Err(UserSearchError::Scope(rejection)) => SearchResponse {
            status: 403,
            body: SearchBody::DetailError {
                detail: DetailError {
                    error: rejection.to_string(),
                },
            },
        },
        Err(error) => match outage::service_unavailable(&error) {
            Some(unavailable) => {
                tracing::warn!(
                    "Database unavailable during user search: {}",
                    outage::class_name(&error)
                );
                SearchResponse {
                    status: unavailable.status,
                    body: SearchBody::Proxy {
                        error: ProxyError {
                            message: unavailable.message,
                            error_type: unavailable.error_type,
                            param: unavailable.param,
                            code: unavailable.code,
                        },
                    },
                }
            }
            None => {
                tracing::error!("Error searching users: {error}");
                SearchResponse {
                    status: 500,
                    body: SearchBody::Detail {
                        detail: format!("Error searching users: {error}"),
                    },
                }
            }
        },
    }
}
