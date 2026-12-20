use betterlite_db::daily_activity_contracts::ExportRow;

// LiteLLM's csv.writer header: the dataclass field names in declaration order
pub const HEADER: [&str; 17] = [
    "date",
    "entity_id",
    "entity_alias",
    "api_key",
    "key_alias",
    "user_id",
    "user_email",
    "model",
    "spend",
    "flat_cost",
    "prompt_tokens",
    "completion_tokens",
    "api_requests",
    "successful_requests",
    "failed_requests",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

// _csv_row(field names): the header goes through the same writer and CRLF terminator as every row
#[must_use]
pub fn header() -> String {
    let mut line = HEADER
        .iter()
        .map(|name| cell_text(name))
        .collect::<Vec<_>>()
        .join(",");
    line.push_str("\r\n");
    line
}

// _csv_row(asdict(row)): csv.writer's QUOTE_MINIMAL over the 17 fields in order
#[must_use]
pub fn row(row: &ExportRow) -> String {
    let cells = [
        cell_text(&row.date),
        cell_text(&row.entity_id),
        row.entity_alias
            .as_deref()
            .map_or_else(String::new, cell_text),
        row.api_key.as_deref().map_or_else(String::new, cell_text),
        row.key_alias.as_deref().map_or_else(String::new, cell_text),
        row.user_id.as_deref().map_or_else(String::new, cell_text),
        row.user_email
            .as_deref()
            .map_or_else(String::new, cell_text),
        row.model.as_deref().map_or_else(String::new, cell_text),
        row.spend.as_f64().to_string(),
        row.flat_cost.as_f64().to_string(),
        row.prompt_tokens.to_string(),
        row.completion_tokens.to_string(),
        row.api_requests.to_string(),
        row.successful_requests.to_string(),
        row.failed_requests.to_string(),
        row.cache_read_input_tokens.to_string(),
        row.cache_creation_input_tokens.to_string(),
    ];
    let mut line = cells.join(",");
    line.push_str("\r\n");
    line
}

// _csv_cell: the formula guard runs on strings only, before quoting
#[must_use]
pub fn cell_text(value: &str) -> String {
    let guarded = if matches!(
        value.chars().next(),
        Some('=' | '+' | '-' | '@' | '\t' | '\r')
    ) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    quote(&guarded)
}

// csv.writer's QUOTE_MINIMAL: a comma, a quote, CR or LF wraps the cell and doubles inner quotes
fn quote(value: &str) -> String {
    if !value
        .chars()
        .any(|character| matches!(character, ',' | '"' | '\r' | '\n'))
    {
        return value.to_owned();
    }
    let mut quoted = String::with_capacity(value.len().saturating_add(2));
    quoted.push('"');
    for character in value.chars() {
        if character == '"' {
            quoted.push('"');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}
