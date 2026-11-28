macro_rules! shape_gemini {
    ($leaves:expr, $input:ident) => {{
        let request = body::object_from_map($input.request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Gemini, source))?;
        $leaves.gemini(GeminiPassthroughInput {
            logging_obj: $input.logging_obj,
            url_route: $input.url_route,
            response_headers: $input.response.response_headers,
            response_body: body::body_text(&$input.response.body).as_bytes(),
            request_body: &request,
            start_time: $input.start_time,
            end_time: $input.end_time,
            kwargs: $input.kwargs,
        })
    }};
}
pub(crate) use shape_gemini;

macro_rules! shape_vertex {
    ($leaves:expr, $input:ident) => {{
        $leaves.vertex(VertexPassthroughInput {
            logging_obj: $input.logging_obj,
            url_route: $input.url_route,
            result: $input.result,
            start_time: $input.start_time,
            end_time: $input.end_time,
            cache_hit: $input.cache_hit,
            status: $input.response.status_code,
            response_headers: $input.response.response_headers,
            response_body: body::body_text(&$input.response.body).as_bytes(),
            request_body: Some($input.request_body),
            call_log: $input.call_log,
            kwargs: $input.kwargs,
        })
    }};
}
pub(crate) use shape_vertex;

macro_rules! shape_anthropic {
    ($leaves:expr, $input:ident) => {{
        let parsed_body = body::object_body($input.response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Anthropic, source))?;
        let request = body::object_from_map($input.request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Anthropic, source))?;
        $leaves.anthropic(
            AnthropicPassthroughInput {
                status_code: $input.response.status_code.as_u16(),
                response_headers: $input.response.response_headers,
                response_text: body::body_text(&$input.response.body),
                response_body: &parsed_body,
                url_route: $input.url_route,
                start_time: $input.start_time.with_timezone(&Utc),
                end_time: $input.end_time.with_timezone(&Utc),
                request_body: &request,
                kwargs: $input.kwargs,
            },
            $input.call_log,
        )
    }};
}
pub(crate) use shape_anthropic;
