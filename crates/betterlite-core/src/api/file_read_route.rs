use std::num::FpCategory;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::files::records::{
    FileKind, FileObject, FilePage, FileStatus, FilesPurpose, ListKind,
};
use serde::Serialize;

use crate::api::file_provider_read::target::FileListing;

mod tests;

// LiteLLM's literals for the refusals this route builds itself
pub const TARGET_NAMES_MESSAGE: &str =
    "target_model_names on list files must be a list of one model name. Example: ['gpt-4o']";
pub const ROUTER_NOT_INITIALIZED_MESSAGE: &str =
    "LLM Router not initialized. Ensure models added to proxy.";
pub const MANAGED_HOOK_MISSING_MESSAGE: &str = "Managed files hook not found";
pub const PROVIDER_OR_TARGET_REQUIRED_MESSAGE: &str =
    "Either 'provider' or 'target_model_names' must be provided e.g. `?target_model_names=gpt-4o`";

// The raw provider sources in LiteLLM's `or` chain, before truthiness picks one
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderHints<'hint> {
    pub path: Option<&'hint str>,
    pub header: Option<&'hint str>,
    pub query: Option<&'hint str>,
    pub body: Option<&'hint JsonValue>,
}

// What the provider chain answers: a name, nothing, or a truthy body value that is not text
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderSelection {
    Named(String),
    Missing,
    NotText(JsonValue),
}

// provider or header or query or body or fallback, where an empty string is falsy exactly as in Python
#[must_use]
pub fn select_provider(hints: ProviderHints<'_>, fallback: Option<&str>) -> ProviderSelection {
    for text in [hints.path, hints.header, hints.query]
        .into_iter()
        .flatten()
    {
        if !text.is_empty() {
            return ProviderSelection::Named(text.to_owned());
        }
    }
    if let Some(value) = hints.body.filter(|value| python_truthy(value)) {
        return match value {
            JsonValue::String(text) => ProviderSelection::Named(text.clone()),
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_) => ProviderSelection::NotText(value.clone()),
        };
    }
    fallback.map_or(ProviderSelection::Missing, |name| {
        ProviderSelection::Named(name.to_owned())
    })
}

// Python's `if value:`, which decides whether a source in the chain is used at all
fn python_truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(flag) => *flag,
        JsonValue::Number(number) => number
            .as_f64()
            .is_some_and(|amount| !matches!(amount.classify(), FpCategory::Zero)),
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(items) => !items.is_empty(),
        JsonValue::Object(fields) => !fields.is_empty(),
    }
}

// target_model_names is split on commas without trimming, and a split that is not one name is refused
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSelection<'target> {
    Missing,
    One(&'target str),
    Many,
}

#[must_use]
pub fn select_target(raw: Option<&str>) -> TargetSelection<'_> {
    let Some(text) = raw.filter(|text| !text.is_empty()) else {
        return TargetSelection::Missing;
    };
    if text.contains(',') {
        TargetSelection::Many
    } else {
        TargetSelection::One(text)
    }
}

// The wire shape of one OpenAIFileObject, with the nullable fields written as null like its pydantic model
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileMetadata {
    pub id: String,
    pub bytes: i64,
    pub created_at: i64,
    pub filename: String,
    pub object: FileKind,
    pub purpose: FilesPurpose,
    pub status: Option<FileStatus>,
    pub expires_at: Option<i64>,
    pub status_details: Option<String>,
}

impl From<&FileObject> for FileMetadata {
    fn from(file: &FileObject) -> Self {
        Self {
            id: file.id.clone(),
            bytes: file.bytes,
            created_at: file.created_at,
            filename: file.filename.clone(),
            object: file.object,
            purpose: file.purpose,
            status: file.status,
            expires_at: file.expires_at,
            status_details: file.status_details.clone(),
        }
    }
}

// build_list_page over a provider list: its own page shape, with the cursor from the list itself
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuiltPage {
    pub object: ListKind,
    pub data: Vec<FileMetadata>,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
    pub has_more: bool,
}

// A page the provider already built, whose undeclared extras stay exactly as they came
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassedPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<ListKind>,
    pub data: Vec<FileMetadata>,
    pub has_more: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum FilePageBody {
    Built(BuiltPage),
    Passed(PassedPage),
}

impl From<FileListing> for FilePageBody {
    fn from(listing: FileListing) -> Self {
        match listing {
            FileListing::Files(files) => Self::Built(built_page(files)),
            FileListing::Page(page) => Self::Passed(passed_page(*page)),
        }
    }
}

#[must_use]
pub fn built_page(files: Vec<FileObject>) -> BuiltPage {
    let first_id = files.first().map(|file| file.id.clone());
    let last_id = files.last().map(|file| file.id.clone());
    let data = files.iter().map(FileMetadata::from).collect();
    BuiltPage {
        object: ListKind::List,
        data,
        first_id,
        last_id,
        has_more: false,
    }
}

fn passed_page(page: FilePage) -> PassedPage {
    PassedPage {
        object: page.object,
        data: page.data.iter().map(FileMetadata::from).collect(),
        has_more: page.has_more,
        first_id: page.first_id,
        last_id: page.last_id,
    }
}

// What GET /files answers after _as_file_list_page, before a success hook can replace it
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ListedResponse {
    Page(FilePageBody),
    File(FileMetadata),
}

// Keep the encoded ID in the response when the caller's routed id carried one
pub fn restore_file_id(file: &mut FileObject, requested: &str, original_file_id: Option<&str>) {
    if original_file_id.is_some_and(|original| !original.is_empty()) && !file.id.is_empty() {
        file.id = requested.to_owned();
    }
}
