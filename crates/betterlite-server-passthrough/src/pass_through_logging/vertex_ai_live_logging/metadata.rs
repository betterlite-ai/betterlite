use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::VertexAiLiveError;

pub(crate) struct Totals {
    pub(crate) prompt_tokens: i64,
    pub(crate) candidates_tokens: i64,
    pub(crate) total_tokens: i64,
    pub(crate) tool_use_tokens: i64,
    pub(crate) prompt_modalities: IndexMap<String, i64>,
    pub(crate) candidate_modalities: IndexMap<String, i64>,
}

pub(crate) const PROMPT_COUNT: &str = "promptTokenCount";
pub(crate) const CANDIDATE_COUNT: &str = "candidatesTokenCount";
pub(crate) const PROMPT_DETAILS: &str = "promptTokensDetails";
pub(crate) const CANDIDATE_DETAILS: &str = "candidatesTokensDetails";

// Every object frame whose usageMetadata is an object is one turn's usage snapshot.
pub(crate) fn snapshots(messages: &[Json]) -> Vec<&IndexMap<String, Json>> {
    let mut found = Vec::new();
    for message in messages {
        if let Some(snapshot) = object_field(message, "usageMetadata") {
            found.push(snapshot);
        }
    }
    found
}

pub(crate) fn object_field<'json>(
    value: &'json Json,
    name: &str,
) -> Option<&'json IndexMap<String, Json>> {
    match value {
        Json::Object(fields) => match fields.get(name) {
            Some(Json::Object(nested)) => Some(nested),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

pub(crate) fn aggregate(messages: &[Json]) -> Result<Option<Totals>, VertexAiLiveError> {
    let snapshots = snapshots(messages);
    if snapshots.is_empty() {
        return Ok(None);
    }
    let prompt_modalities = modality_totals(&snapshots, PROMPT_DETAILS, PROMPT_COUNT)?;
    let candidate_modalities = modality_totals(&snapshots, CANDIDATE_DETAILS, CANDIDATE_COUNT)?;
    let totals = Totals {
        prompt_tokens: summed_count(&snapshots, PROMPT_COUNT)?,
        candidates_tokens: summed_count(&snapshots, CANDIDATE_COUNT)?,
        total_tokens: summed_count(&snapshots, "totalTokenCount")?,
        tool_use_tokens: summed_count(&snapshots, "toolUsePromptTokenCount")?,
        prompt_modalities,
        candidate_modalities,
    };
    Ok(Some(totals))
}

fn summed_count(
    snapshots: &[&IndexMap<String, Json>],
    name: &'static str,
) -> Result<i64, VertexAiLiveError> {
    let mut total = 0_i64;
    for snapshot in snapshots {
        let count = count(snapshot, name)?;
        total = total
            .checked_add(count)
            .ok_or(VertexAiLiveError::CountOverflow { field: name })?;
    }
    Ok(total)
}

pub(crate) fn count(
    snapshot: &IndexMap<String, Json>,
    name: &'static str,
) -> Result<i64, VertexAiLiveError> {
    match snapshot.get(name) {
        None => Ok(0),
        Some(Json::Number(number)) => number
            .as_i64()
            .ok_or(VertexAiLiveError::CountNotInteger { field: name }),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(VertexAiLiveError::CountNotInteger { field: name })
        }
    }
}

fn modality_totals(
    snapshots: &[&IndexMap<String, Json>],
    details: &'static str,
    declared: &'static str,
) -> Result<IndexMap<String, i64>, VertexAiLiveError> {
    let mut totals: IndexMap<String, i64> = IndexMap::new();
    for snapshot in snapshots {
        for (modality, count) in resolved_counts(snapshot, details, declared)? {
            let total = totals.entry(modality).or_insert(0);
            *total = total
                .checked_add(count)
                .ok_or(VertexAiLiveError::CountOverflow { field: declared })?;
        }
    }
    totals.retain(|_, total| *total > 0);
    Ok(totals)
}

// LiteLLM resolves the lone entry without a tokenCount against its own snapshot's declared count.
fn resolved_counts(
    snapshot: &IndexMap<String, Json>,
    details: &'static str,
    declared: &'static str,
) -> Result<Vec<(String, i64)>, VertexAiLiveError> {
    let mut priced = Vec::new();
    let mut unpriced = Vec::new();
    for entry in detail_entries(snapshot.get(details)) {
        let modality = modality(entry, details)?;
        match entry.get("tokenCount") {
            Some(Json::Number(number)) => match number.as_i64() {
                Some(count) => priced.push((modality, count)),
                None => unpriced.push(modality),
            },
            Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
            | None => unpriced.push(modality),
        }
    }
    let Some(declared_total) = declared_integer(snapshot.get(declared)) else {
        return Ok(priced);
    };
    let [modality] = unpriced.as_slice() else {
        return Ok(priced);
    };
    let mut used = 0_i64;
    for (_, count) in &priced {
        used = used
            .checked_add(*count)
            .ok_or(VertexAiLiveError::CountOverflow { field: declared })?;
    }
    let residual = declared_total
        .checked_sub(used)
        .ok_or(VertexAiLiveError::CountOverflow { field: declared })?;
    if residual > 0 {
        priced.push((modality.clone(), residual));
    }
    Ok(priced)
}

fn detail_entries(raw: Option<&Json>) -> Vec<&IndexMap<String, Json>> {
    let Some(Json::List(items)) = raw else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in items {
        if let Json::Object(fields) = item {
            entries.push(fields);
        }
    }
    entries
}

fn declared_integer(raw: Option<&Json>) -> Option<i64> {
    match raw {
        Some(Json::Number(number)) => number.as_i64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn modality(
    entry: &IndexMap<String, Json>,
    details: &'static str,
) -> Result<String, VertexAiLiveError> {
    match entry.get("modality") {
        None => Ok("TEXT".to_owned()),
        Some(Json::Text(name)) => Ok(name.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(VertexAiLiveError::ModalityNotString { field: details })
        }
    }
}
