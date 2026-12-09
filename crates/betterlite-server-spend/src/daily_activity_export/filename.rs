use betterlite_analytics::canonical_date::parse_canonical_date;
use betterlite_db::daily_activity_contracts::ExportType;
use chrono::NaiveDate;

use crate::daily_activity_export::FileFormat;
use crate::daily_activity_scopes::resolvers::Entity;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid isoformat string: '{text}'")]
pub struct ScopeDateError {
    pub text: String,
}

// _export_filename: the resolver's entity name, the resolved scope's ISO dates, the wire export type
pub fn export_filename(
    entity: Entity,
    start_date: &str,
    end_date: &str,
    export_type: ExportType,
    file_format: FileFormat,
) -> Result<String, ScopeDateError> {
    let start = iso_date(start_date)?;
    let end = iso_date(end_date)?;
    Ok(format!(
        "{}-usage-{start}-{end}-{}.{}",
        entity.name(),
        export_type_name(export_type),
        file_format.extension()
    ))
}

// _content_disposition: attachment with the file name in double quotes
pub fn content_disposition(
    entity: Entity,
    start_date: &str,
    end_date: &str,
    export_type: ExportType,
    file_format: FileFormat,
) -> Result<String, ScopeDateError> {
    let name = export_filename(entity, start_date, end_date, export_type, file_format)?;
    Ok(format!("attachment; filename=\"{name}\""))
}

// ExportType.value in LiteLLM, which the file name carries
#[must_use]
pub const fn export_type_name(export_type: ExportType) -> &'static str {
    match export_type {
        ExportType::Daily => "daily",
        ExportType::DailyWithKeys => "daily_with_keys",
        ExportType::DailyWithModels => "daily_with_models",
        ExportType::DailyWithUsers => "daily_with_users",
    }
}

// date.fromisoformat: a scope date that is not YYYY-MM-DD fails the request like LiteLLM's ValueError
fn iso_date(text: &str) -> Result<NaiveDate, ScopeDateError> {
    parse_canonical_date(text).ok_or_else(|| ScopeDateError {
        text: text.to_owned(),
    })
}
