use std::num::FpCategory;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::files::records::{
    FileKind, FileObject, FilePage, FileStatus, FilesPurpose, ListKind,
};
use serde::Serialize;

use crate::api::file_provider_read::target::FileListing;

mod tests;

pub const TARGET_NAMES_MESSAGE: &str =
    "target_model_names on list files must be a list of one model name. Example: ['gpt-4o']";
pub const ROUTER_NOT_INITIALIZED_MESSAGE: &str =
    "LLM Router not initialized. Ensure models added to proxy.";
pub const MANAGED_HOOK_MISSING_MESSAGE: &str = "Managed files hook not found";
pub const PROVIDER_OR_TARGET_REQUIRED_MESSAGE: &str =
    "Either 'provider' or 'target_model_names' must be provided e.g. `?target_model_names=gpt-4o`";

#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderHints<'hint> {
    pub path: Option<&'hint str>,
    pub header: Option<&'hint str>,
    pub query: Option<&'hint str>,
    pub body: Option<&'hint JsonValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderSelection {
    Named(String),
    Missing,
    NotText(JsonValue),
}

#[must_use]
pub fn select_provider(hints: ProviderHints<'_>, fallback: Option<&str>) -> ProviderSelection {
    if let Some(text) = [hints.path, hints.header, hints.query]
        .into_iter()
        .flatten()
        .find(|text| !text.is_empty())
    {
        return ProviderSelection::Named(text.to_owned());
    }
    match hints.body.filter(|value| python_truthy(value)) {
        Some(JsonValue::String(text)) => ProviderSelection::Named(text.clone()),
        Some(value) => ProviderSelection::NotText(value.clone()),
        None => fallback.map_or(ProviderSelection::Missing, |name| {
            ProviderSelection::Named(name.to_owned())
        }),
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSelection<'target> {
    Missing,
    One(&'target str),
    Many,
}

#[must_use]
pub fn select_target(raw: Option<&str>) -> TargetSelection<'_> {
    match raw.filter(|text| !text.is_empty()) {
        None => TargetSelection::Missing,
        Some(text) if text.contains(',') => TargetSelection::Many,
        Some(text) => TargetSelection::One(text),
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuiltPage {
    pub object: ListKind,
    pub data: Vec<FileMetadata>,
    pub first_id: Option<String>,
    pub last_id: Option<String>,
    pub has_more: bool,
}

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
pub enum ListedResponse {
    Built(BuiltPage),
    Passed(PassedPage),
    File(FileMetadata),
}

impl From<FileListing> for ListedResponse {
    fn from(listing: FileListing) -> Self {
        match listing {
            FileListing::Files(files) => Self::Built(built_page(files)),
            FileListing::Page(page) => Self::Passed(PassedPage {
                object: page.object,
                data: page.data.iter().map(FileMetadata::from).collect(),
                has_more: page.has_more,
                first_id: page.first_id,
                last_id: page.last_id,
            }),
        }
    }
}

#[must_use]
pub fn built_page(files: Vec<FileObject>) -> BuiltPage {
    BuiltPage {
        object: ListKind::List,
        first_id: files.first().map(|file| file.id.clone()),
        last_id: files.last().map(|file| file.id.clone()),
        data: files.iter().map(FileMetadata::from).collect(),
        has_more: false,
    }
}

pub fn restore_file_id(file: &mut FileObject, requested: &str, original_file_id: Option<&str>) {
    if original_file_id.is_some_and(|original| !original.is_empty()) && !file.id.is_empty() {
        file.id = requested.to_owned();
    }
}
