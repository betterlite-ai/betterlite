macro_rules! shape_azure_speech {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            response,
            url_route,
            result,
            kwargs,
            ..
        } = $input;
        $leaves.azure_speech(AzureSpeechArguments {
            logging_obj,
            url_route,
            response_body: body::body_text(&response.body).as_bytes(),
            request_body: None,
            result,
            kwargs: &kwargs,
        })
    }};
}

pub(crate) use shape_azure_speech;

// The Transcribe handler input: the request headers and body, the operation's times and its cost.
macro_rules! shape_transcribe {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            request_headers,
            request_body,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
            ..
        } = $input;
        $leaves.transcribe(TranscribeArguments {
            logging_obj,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            request_headers,
            request_body,
            response_cost: Decimal::ZERO,
            kwargs,
        })
    }};
}

pub(crate) use shape_transcribe;

// The Deepgram listener input: the upstream URL the messages arrived on and the list's members.
macro_rules! shape_deepgram {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            request_url,
            response_body,
            kwargs,
            ..
        } = $input;
        let messages = body::list_members(response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::DeepgramListen, source))?;
        $leaves
            .deepgram_listen(DeepgramArguments {
                logging_obj,
                upstream_url: request_url.as_str(),
                messages: &messages,
                kwargs: &kwargs,
            })
            .await
    }};
}

pub(crate) use shape_deepgram;

// The Fal handler input: the response body as JSON, the request body and the queue the services set.
macro_rules! shape_fal_ai {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            request_body,
            url_route,
            response_body,
            kwargs,
            ..
        } = $input;
        let parsed_body = Json::Object(
            body::object_body(response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))?,
        );
        let request = body::object_from_map(request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))?;
        $leaves.fal_ai(FalArguments {
            logging_obj,
            url_route,
            response_body: &parsed_body,
            request_body: &request,
            kwargs: &kwargs,
        })
    }};
}

pub(crate) use shape_fal_ai;
