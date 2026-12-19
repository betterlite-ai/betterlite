macro_rules! shape_chat {
    ($leaves:expr, $input:ident, $branch:expr, $leaf:ident) => {{
        let (parsed_body, request, split) = chat_parts(
            $branch,
            $input.response_body.as_ref(),
            $input.request_body,
            &$input.kwargs,
        )?;
        let outcome = $leaves.$leaf(PassthroughChatInput {
            upstream: UpstreamChatReply {
                status_code: $input.response.status_code.as_u16(),
                body: body::body_text(&$input.response.body).as_bytes(),
            },
            response_body: &parsed_body,
            call_log: $input.call_log,
            url_route: $input.url_route,
            start_time: $input.start_time,
            end_time: $input.end_time,
            request_body: &request,
            kwargs: split.kwargs,
        })?;
        Ok(chat_outcome(outcome, split.remainder))
    }};
}
pub(crate) use shape_chat;
