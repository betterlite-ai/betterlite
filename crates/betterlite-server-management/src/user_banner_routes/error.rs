use super::decode::BannerInputError;
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_db::auxiliary_repository::repository::TableError;
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum BannerError {
    #[error("only proxy administrators can publish banners")]
    Forbidden,
    #[error("database is not connected")]
    NoDatabase,
    #[error(transparent)]
    Input(#[from] BannerInputError),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Serialize)]
struct Detail<T> {
    detail: T,
}

#[derive(Serialize)]
struct Issue {
    loc: Vec<String>,
    msg: String,
    #[serde(rename = "type")]
    kind: &'static str,
}

impl IntoResponse for BannerError {
    fn into_response(self) -> Response {
        let (status, detail) = match self {
            Self::Input(error) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(Detail {
                        detail: vec![issue(&error)],
                    }),
                )
                    .into_response();
            }
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                "only proxy administrators can publish banners",
            ),
            Self::NoDatabase => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database is not connected",
            ),
            Self::Table(_) | Self::Json(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "banner persistence failed",
            ),
        };
        (status, Json(Detail { detail })).into_response()
    }
}

fn issue(error: &BannerInputError) -> Issue {
    let (field, kind) = match error {
        BannerInputError::MessageLength => ("message".to_owned(), "string_too_long"),
        BannerInputError::EmptyMessage | BannerInputError::BodyLimit => {
            (String::new(), "value_error")
        }
        BannerInputError::NotAnObject => (String::new(), "model_attributes_type"),
        BannerInputError::Json(_) => (String::new(), "json_invalid"),
        BannerInputError::Field(source) if !source.inner().is_data() => {
            (String::new(), "json_invalid")
        }
        BannerInputError::Field(source) => {
            let path = source.path().to_string();
            let kind = match path.as_str() {
                "enabled" => "bool_type",
                "message" => "string_type",
                "severity" => "literal_error",
                _ => "json_invalid",
            };
            (path, kind)
        }
    };
    let mut loc = vec!["body".to_owned()];
    if !field.is_empty() && field != "." {
        loc.push(field);
    }
    Issue {
        loc,
        msg: error.to_string(),
        kind,
    }
}
