use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::tools::{metadata_variable_name, names_csv};

pub(super) struct FilterMetadata<'names> {
    pub(super) mcp_count: usize,
    pub(super) filtered_names: &'names [String],
    pub(super) native_count: usize,
    pub(super) total_after: usize,
}

#[derive(Debug, thiserror::Error)]
enum MetadataError {
    #[error("request field {key} is not an object")]
    NotAnObject { key: String },
}

pub(super) fn emit_filter_metadata_safe(data: &mut JsonMap, metadata: &FilterMetadata<'_>) {
    if let Err(error) = emit_filter_metadata(data, metadata) {
        tracing::warn!("Failed to emit semantic filter metadata: {error}");
    }
}

fn emit_filter_metadata(
    data: &mut JsonMap,
    metadata: &FilterMetadata<'_>,
) -> Result<(), MetadataError> {
    if metadata.mcp_count == 0_usize {
        tracing::info!(
            "Semantic tool filter: all {} tools are native, no MCP filtering applied",
            metadata.native_count
        );
        return Ok(());
    }
    let stats = format!("{}->{}", metadata.mcp_count, metadata.filtered_names.len());
    let csv = names_csv(metadata.filtered_names);
    let key = metadata_variable_name(data);
    let entry = data
        .entry(key.to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    let JsonValue::Object(fields) = entry else {
        return Err(MetadataError::NotAnObject {
            key: key.to_owned(),
        });
    };
    fields.insert(
        "litellm_semantic_filter_stats".to_owned(),
        JsonValue::String(stats.clone()),
    );
    fields.insert(
        "litellm_semantic_filter_tools".to_owned(),
        JsonValue::String(csv),
    );
    tracing::info!(
        "Semantic tool filter: {} MCP tools ({} native preserved, {} total)",
        stats,
        metadata.native_count,
        metadata.total_after
    );
    Ok(())
}
