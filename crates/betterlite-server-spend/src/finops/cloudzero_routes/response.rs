use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::finops::cloudzero_settings::CloudZeroSettings;
use betterlite_models::cloudzero_endpoints::{
    CloudZeroExportResponse, CloudZeroInitResponse, CloudZeroSettingsView,
};
use betterlite_models::decisions::Json;
use betterlite_redact::structured::SensitiveDataMasker;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use crate::finops::cloudzero::schedule::dry_run::{DryRunExport, DryRunSummary};

#[derive(Debug, thiserror::Error)]
pub(crate) enum PreviewError {
    #[error("the dry run total cost is not a JSON number")]
    Cost(#[source] serde_json::Error),
    #[error("the dry run count does not fit in a JSON number")]
    Count,
}

// get_cloudzero_settings_view: null fields when nothing is configured, otherwise the masked key.
pub(crate) fn settings_view(settings: Option<&CloudZeroSettings>) -> CloudZeroSettingsView {
    let configured = settings.filter(|settings| {
        settings.api_key.is_some()
            || settings.connection_id.is_some()
            || settings.timezone.is_some()
    });
    let Some(settings) = configured else {
        return CloudZeroSettingsView {
            api_key_masked: None,
            connection_id: None,
            timezone: None,
            status: None,
        };
    };
    let masker = SensitiveDataMasker::default();
    CloudZeroSettingsView {
        api_key_masked: settings
            .api_key
            .as_ref()
            .map(|key| masker.mask_value(key.expose_secret())),
        connection_id: settings.connection_id.clone(),
        timezone: settings.timezone.clone(),
        status: Some(String::from("configured")),
    }
}

pub(crate) fn init_response(message: &str) -> CloudZeroInitResponse {
    CloudZeroInitResponse {
        message: message.to_owned(),
        status: String::from("success"),
    }
}

pub(crate) fn dry_run_response(
    export: DryRunExport,
) -> Result<CloudZeroExportResponse, PreviewError> {
    let summary = summary_json(&export.summary)?;
    let mut data = IndexMap::new();
    data.insert(
        "usage_data".to_owned(),
        Json::List(export.usage_data.iter().map(row_json).collect()),
    );
    data.insert(
        "cbf_data".to_owned(),
        Json::List(export.cbf_data.iter().map(row_json).collect()),
    );
    data.insert("summary".to_owned(), summary.clone());
    Ok(CloudZeroExportResponse {
        message: String::from("CloudZero dry run export completed successfully."),
        status: String::from("success"),
        records_exported: None,
        dry_run_data: Some(Json::Object(data)),
        summary: Some(summary),
    })
}

pub(crate) fn export_response() -> CloudZeroExportResponse {
    CloudZeroExportResponse {
        message: String::from("CloudZero export completed successfully"),
        status: String::from("success"),
        records_exported: None,
        dry_run_data: None,
        summary: None,
    }
}

fn row_json(row: &BTreeMap<String, JsonData>) -> Json {
    Json::Object(
        row.iter()
            .map(|(name, value)| (name.clone(), value_json(value)))
            .collect(),
    )
}

fn value_json(value: &JsonData) -> Json {
    match value {
        JsonData::Null => Json::Null,
        JsonData::Bool(flag) => Json::Bool(*flag),
        JsonData::Number(number) => Json::Number(number.clone()),
        JsonData::String(text) => Json::Text(text.clone()),
        JsonData::Array(items) => Json::List(items.iter().map(value_json).collect()),
        JsonData::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), value_json(field)))
                .collect(),
        ),
    }
}

fn summary_json(summary: &DryRunSummary) -> Result<Json, PreviewError> {
    let total_records = u64::try_from(summary.total_records).map_err(|_| PreviewError::Count)?;
    let unique_accounts =
        u64::try_from(summary.unique_accounts).map_err(|_| PreviewError::Count)?;
    let unique_services =
        u64::try_from(summary.unique_services).map_err(|_| PreviewError::Count)?;
    let total_cost = summary
        .total_cost
        .to_string()
        .parse::<Number>()
        .map_err(PreviewError::Cost)?;
    let mut object = IndexMap::new();
    object.insert(
        "total_records".to_owned(),
        Json::Number(Number::from(total_records)),
    );
    object.insert("total_cost".to_owned(), Json::Number(total_cost));
    object.insert(
        "total_tokens".to_owned(),
        Json::Number(Number::from(summary.total_tokens)),
    );
    object.insert(
        "unique_accounts".to_owned(),
        Json::Number(Number::from(unique_accounts)),
    );
    object.insert(
        "unique_services".to_owned(),
        Json::Number(Number::from(unique_services)),
    );
    Ok(Json::Object(object))
}
