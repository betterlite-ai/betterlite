macro_rules! shape_cohere {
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
        let (parsed_body, request, split) = chat_parts(
            ProviderBranch::Cohere,
            response_body.as_ref(),
            request_body,
            &kwargs,
        )?;
        let outcome = $leaves.cohere(PassthroughChatInput {
            upstream: UpstreamChatReply {
                status_code: response.status_code.as_u16(),
                body: body::body_text(&response.body).as_bytes(),
            },
            response_body: &parsed_body,
            call_log,
            url_route,
            start_time,
            end_time,
            request_body: &request,
            kwargs: split.kwargs,
        })?;
        Ok(chat_outcome(outcome, split.remainder))
    }};
}

pub(crate) use shape_cohere;

// The OpenAI chat handler input, built the same way for the OpenAI branch of the same leaf.
macro_rules! shape_openai {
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
        let (parsed_body, request, split) = chat_parts(
            ProviderBranch::OpenAi,
            response_body.as_ref(),
            request_body,
            &kwargs,
        )?;
        let outcome = $leaves.openai(PassthroughChatInput {
            upstream: UpstreamChatReply {
                status_code: response.status_code.as_u16(),
                body: body::body_text(&response.body).as_bytes(),
            },
            response_body: &parsed_body,
            call_log,
            url_route,
            start_time,
            end_time,
            request_body: &request,
            kwargs: split.kwargs,
        })?;
        Ok(chat_outcome(outcome, split.remainder))
    }};
}

pub(crate) use shape_openai;
