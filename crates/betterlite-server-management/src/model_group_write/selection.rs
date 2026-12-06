use axum::http::StatusCode;

use crate::model_group_data::errors::HttpFailure;

use super::failure::WriteFailure;

// LiteLLM's use_model_ids flag: ids win whenever that list is nonempty, and neither list nonempty is the 400 both handlers share.
#[derive(Clone, Copy)]
pub(crate) enum Selection {
    Ids,
    Names,
}

pub(crate) fn selection_of(
    model_names: Option<&[String]>,
    model_ids: Option<&[String]>,
) -> Result<Selection, WriteFailure> {
    let has_names = model_names.is_some_and(|names| !names.is_empty());
    let has_ids = model_ids.is_some_and(|ids| !ids.is_empty());
    if !has_names && !has_ids {
        return Err(WriteFailure::Answer(HttpFailure {
            status: StatusCode::BAD_REQUEST,
            message: "Either model_names or model_ids must be provided and non-empty".to_owned(),
        }));
    }
    if has_ids {
        return Ok(Selection::Ids);
    }
    Ok(Selection::Names)
}
