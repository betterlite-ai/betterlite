use betterlite_config::sections::settings::JsonValue;

#[must_use]
pub fn record_team_ids(records: &[JsonValue]) -> Vec<String> {
    let mut ids = Vec::with_capacity(records.len());
    for record in records {
        if let Some(team_id) = record.get("team_id").and_then(|value| value.as_str()) {
            ids.push(team_id.to_owned());
        }
    }
    ids
}
