use crate::api::responses_create::error::InterceptionError;

pub const FILE_SEARCH_ENTRY: &str = "responses_emulated_file_search";

#[must_use]
pub fn refusal_entry(error: &InterceptionError) -> Option<&'static str> {
    match error.message.as_str() {
        FILE_SEARCH_ENTRY => Some(FILE_SEARCH_ENTRY),
        _ => None,
    }
}

pub(crate) fn refusal(entry: &str) -> InterceptionError {
    InterceptionError {
        message: entry.to_owned(),
        source: None,
    }
}
