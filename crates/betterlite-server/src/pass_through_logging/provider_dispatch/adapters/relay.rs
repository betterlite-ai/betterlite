macro_rules! shape_cursor {
    ($leaves:expr, $input:ident) => {{
        let parsed_body = Json::Object(
            body::object_body($input.response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Cursor, source))?,
        );
        let request = Json::Object(
            body::object_from_map($input.request_body)
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Cursor, source))?,
        );
        $leaves.cursor(CursorPassthroughInput {
            logging_obj: $input.logging_obj,
            method: $input.request_method,
            url_route: $input.url_route,
            response_body: &parsed_body,
            request_body: &request,
            result: $input.result,
            start_time: $input.start_time,
            end_time: $input.end_time,
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs,
        })
    }};
}
pub(crate) use shape_cursor;

macro_rules! shape_comprehend_medical {
    ($leaves:expr, $input:ident) => {{
        let request = Json::Object(body::object_from_map($input.request_body).map_err(
            |source| ProviderLogError::handler(ProviderBranch::ComprehendMedical, source),
        )?);
        $leaves.comprehend_medical(ComprehendMedicalInput {
            logging_obj: $input.logging_obj,
            request_headers: $input.request_headers,
            request_body: &request,
            url_route: $input.url_route,
            result: $input.result,
            start_time: $input.start_time,
            end_time: $input.end_time,
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs,
        })
    }};
}
pub(crate) use shape_comprehend_medical;

macro_rules! shape_tinyfish {
    ($leaves:expr, $input:ident) => {{
        let parsed_body = body::optional_object_body($input.response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Tinyfish, source))?;
        let value = parsed_body.map(Json::Object);
        $leaves.tinyfish(BlockingRun {
            logging_obj: $input.logging_obj,
            response_body: value.as_ref(),
            result: $input.result,
            kwargs: &$input.kwargs,
        })
    }};
}
pub(crate) use shape_tinyfish;

macro_rules! shape_typesafe {
    ($leaves:expr, $input:ident) => {{
        let parsed_body = Json::Object(
            body::object_body($input.response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Typesafe, source))?,
        );
        let request = Json::Object(
            body::object_from_map($input.request_body)
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Typesafe, source))?,
        );
        $leaves.typesafe(&TypesafePassthroughInput {
            logging_obj: $input.logging_obj,
            response_body: &parsed_body,
            request_body: &request,
            custom_llm_provider: $input.custom_llm_provider.unwrap_or_default(),
            url_route: $input.url_route,
            result: $input.result,
            start_time: $input.start_time,
            end_time: $input.end_time,
            cache_hit: $input.cache_hit,
            kwargs: $input.kwargs,
        })
    }};
}
pub(crate) use shape_typesafe;
