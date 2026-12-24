use super::query::Filter;

const MARKER: &str = "litellm_gateway_injected_cache";

pub(super) fn statement(filter: Filter) -> String {
    let injected = format!(
        "(jsonb_typeof(metadata->'{MARKER}') = 'string' AND (metadata->>'{MARKER}' = '' OR metadata->>'{MARKER}' = model_id))"
    );
    let reads = token_expression(&[
        "cache_read_input_tokens",
        "prompt_tokens_details,cached_tokens",
    ]);
    let predicate = match filter {
        Filter::Injected => injected,
        Filter::Hits => format!("{reads} > 0"),
        Filter::All => {
            let writes = token_expression(&[
                "cache_creation_input_tokens",
                "prompt_tokens_details,cache_write_tokens",
                "prompt_tokens_details,cache_creation_tokens",
            ]);
            format!("({injected} OR {reads} > 0 OR {writes} > 0)")
        }
    };
    format!(
        r#"SELECT row_to_json(cache_request)::text FROM (
        SELECT request_id, "startTime" AS start_time, "endTime" AS end_time,
            model, model_id, custom_llm_provider, spend,
            CASE WHEN jsonb_typeof(metadata->'usage_object') = 'object'
                THEN metadata->'usage_object' END AS usage_object,
            CASE WHEN jsonb_typeof(metadata->'cost_breakdown') = 'object'
                THEN metadata->'cost_breakdown' END AS cost_breakdown,
            CASE WHEN jsonb_typeof(metadata->'{MARKER}') = 'string'
                THEN metadata->>'{MARKER}' END AS gateway_marker
        FROM "LiteLLM_SpendLogs"
        WHERE "startTime" >= ($1::text::timestamptz AT TIME ZONE 'UTC')
            AND "startTime" <= ($2::text::timestamptz AT TIME ZONE 'UTC')
            AND COALESCE(LOWER(cache_hit), 'false') != 'true'
            AND {predicate}
            AND ($4::text::timestamptz IS NULL OR
                ("startTime", request_id) < (($4::text::timestamptz AT TIME ZONE 'UTC'), $5::text))
        ORDER BY "startTime" DESC, request_id DESC LIMIT $3::integer
    ) cache_request"#
    )
}

fn token_expression(paths: &[&str]) -> String {
    let candidates: Vec<String> = paths.iter().map(|path| {
        let value = format!("metadata #> '{{usage_object,{path}}}'");
        format!("NULLIF((CASE WHEN jsonb_typeof({value}) = 'number' THEN ({value} #>> '{{}}')::numeric WHEN {value} = 'true'::jsonb THEN 1 WHEN {value} = 'false'::jsonb THEN 0 END), 0)")
    }).collect();
    format!("TRUNC(COALESCE({}, 0))", candidates.join(", "))
}
