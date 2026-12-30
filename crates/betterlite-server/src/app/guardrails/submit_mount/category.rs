use axum::Json;
use axum::body::{HttpBody as _, to_bytes};
use axum::extract::MatchedPath;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::{Deserialize, Serialize};

pub(super) const PATH: &str = "/guardrails/ui/category_yaml/{category_name}";

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Format {
    Json,
    Yaml,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Download {
    pub(super) category_name: String,
    pub(super) yaml_content: String,
    pub(super) file_type: Format,
}

impl Download {
    pub(super) fn restore_source(&mut self) {
        // The repository's EOF fixer adds a newline to these JSON assets. Leave local replacements intact.
        let bundled = match (&self.file_type, self.category_name.as_str()) {
            (Format::Json, "harm_toxic_abuse") => include_str!(
                "../../../../../betterlite-config/assets/content_filter/categories/harm_toxic_abuse.json"
            ),
            (Format::Json, "harm_toxic_abuse_au") => include_str!(
                "../../../../../betterlite-config/assets/content_filter/categories/harm_toxic_abuse_au.json"
            ),
            (Format::Json, "harm_toxic_abuse_de") => include_str!(
                "../../../../../betterlite-config/assets/content_filter/categories/harm_toxic_abuse_de.json"
            ),
            (Format::Json, "harm_toxic_abuse_es") => include_str!(
                "../../../../../betterlite-config/assets/content_filter/categories/harm_toxic_abuse_es.json"
            ),
            (Format::Json, "harm_toxic_abuse_fr") => include_str!(
                "../../../../../betterlite-config/assets/content_filter/categories/harm_toxic_abuse_fr.json"
            ),
            (Format::Json | Format::Yaml, _) => return,
        };
        if self.yaml_content == bundled
            && let Some(source) = bundled.strip_suffix('\n')
        {
            source.clone_into(&mut self.yaml_content);
        }
    }
}

pub(super) async fn download(path: MatchedPath, response: Response) -> Response {
    if path.as_str() != PATH || response.status() != StatusCode::OK {
        return response;
    }
    let Some(limit) = response
        .body()
        .size_hint()
        .exact()
        .and_then(|length| usize::try_from(length).ok())
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(bytes) = to_bytes(response.into_body(), limit).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut body) = serde_json::from_slice::<Download>(&bytes) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    body.restore_source();
    Json(body).into_response()
}
