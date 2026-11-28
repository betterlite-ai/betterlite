macro_rules! shape_gemini {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            response,
            request_body,
            url_route,
            start_time,
            end_time,
            kwargs,
            ..
        } = $input;
        let request = body::object_from_map(request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Gemini, source))?;
        $leaves.gemini(GeminiPassthroughInput {
            logging_obj,
            url_route,
            response_headers: response.response_headers,
            response_body: body::body_text(&response.body).as_bytes(),
            request_body: &request,
            start_time,
            end_time,
            kwargs,
        })
    }};
}

pub(crate) use shape_gemini;

// The Vertex handler input: the status, the result, the times and the call log it writes through.
macro_rules! shape_vertex {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            response,
            request_body,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            call_log,
            kwargs,
            ..
        } = $input;
        $leaves.vertex(VertexPassthroughInput {
            logging_obj,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            status: response.status_code,
            response_headers: response.response_headers,
            response_body: body::body_text(&response.body).as_bytes(),
            request_body: Some(request_body),
            call_log,
            kwargs,
        })
    }};
}

pub(crate) use shape_vertex;

// The Anthropic handler input: both bodies as typed objects, the response text and the call log.
macro_rules! shape_anthropic {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            response,
            request_body,
            url_route,
            start_time,
            end_time,
            call_log,
            response_body,
            kwargs,
            ..
        } = $input;
        let parsed_body = body::object_body(response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Anthropic, source))?;
        let request = body::object_from_map(request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Anthropic, source))?;
        $leaves.anthropic(
            AnthropicPassthroughInput {
                status_code: response.status_code.as_u16(),
                response_headers: response.response_headers,
                response_text: body::body_text(&response.body),
                response_body: &parsed_body,
                url_route,
                start_time: start_time.with_timezone(&Utc),
                end_time: end_time.with_timezone(&Utc),
                request_body: &request,
                kwargs,
            },
            call_log,
        )
    }};
}

pub(crate) use shape_anthropic;
