macro_rules! shape_azure_speech {
    ($leaves:expr, $input:ident) => {{
        $leaves.azure_speech(AzureSpeechArguments {
            logging_obj: $input.logging_obj,
            url_route: $input.url_route,
            response_body: body::body_text(&$input.response.body).as_bytes(),
            request_body: None,
            result: $input.result,
            kwargs: &$input.kwargs,
        })
    }};
}
pub(crate) use shape_azure_speech;

macro_rules! shape_transcribe {
    ($leaves:expr, $input:ident) => {{
        $leaves.transcribe(TranscribeArguments {
            logging_obj: $input.logging_obj,
            url_route: $input.url_route,
            result: $input.result,
            start_time: $input.start_time,
            end_time: $input.end_time,
            cache_hit: $input.cache_hit,
            request_headers: $input.request_headers,
            request_body: $input.request_body,
            response_cost: Decimal::ZERO,
            kwargs: $input.kwargs,
        })
    }};
}
pub(crate) use shape_transcribe;

macro_rules! shape_deepgram {
    ($leaves:expr, $input:ident) => {{
        let messages = body::list_members($input.response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::DeepgramListen, source))?;
        $leaves
            .deepgram_listen(DeepgramArguments {
                logging_obj: $input.logging_obj,
                upstream_url: $input.request_url.as_str(),
                messages: &messages,
                kwargs: &$input.kwargs,
            })
            .await
    }};
}
pub(crate) use shape_deepgram;

macro_rules! shape_fal_ai {
    ($leaves:expr, $input:ident) => {{
        let parsed_body = Json::Object(
            body::object_body($input.response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))?,
        );
        let request = body::object_from_map($input.request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))?;
        $leaves.fal_ai(FalArguments {
            logging_obj: $input.logging_obj,
            url_route: $input.url_route,
            response_body: &parsed_body,
            request_body: &request,
            kwargs: &$input.kwargs,
        })
    }};
}
pub(crate) use shape_fal_ai;
