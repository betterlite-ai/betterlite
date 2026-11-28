macro_rules! shape_cursor {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            request_method,
            request_body,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            response_body,
            kwargs,
            ..
        } = $input;
        let parsed_body = Json::Object(
            body::object_body(response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Cursor, source))?,
        );
        let request = Json::Object(
            body::object_from_map(request_body)
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Cursor, source))?,
        );
        $leaves.cursor(CursorPassthroughInput {
            logging_obj,
            method: request_method,
            url_route,
            response_body: &parsed_body,
            request_body: &request,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
        })
    }};
}

pub(crate) use shape_cursor;

// The Comprehend Medical handler input: the request headers and both bodies as JSON.
macro_rules! shape_comprehend_medical {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            request_body,
            request_headers,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
            ..
        } = $input;
        let request = Json::Object(body::object_from_map(request_body).map_err(|source| {
            ProviderLogError::handler(ProviderBranch::ComprehendMedical, source)
        })?);
        $leaves.comprehend_medical(ComprehendMedicalInput {
            logging_obj,
            request_headers,
            request_body: &request,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
        })
    }};
}

pub(crate) use shape_comprehend_medical;

// The Tinyfish handler input: the response body as an object when it is one, and the result.
macro_rules! shape_tinyfish {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            result,
            response_body,
            kwargs,
            ..
        } = $input;
        let parsed_body = body::optional_object_body(response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Tinyfish, source))?;
        let value = parsed_body.map(Json::Object);
        $leaves.tinyfish(BlockingRun {
            logging_obj,
            response_body: value.as_ref(),
            result,
            kwargs: &kwargs,
        })
    }};
}

pub(crate) use shape_tinyfish;

// The Typesafe handler input: both bodies as JSON and the provider the caller named.
macro_rules! shape_typesafe {
    ($leaves:expr, $input:ident) => {{
        let ProviderLogInput {
            logging_obj,
            request_body,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            response_body,
            custom_llm_provider,
            kwargs,
            ..
        } = $input;
        let parsed_body = Json::Object(
            body::object_body(response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Typesafe, source))?,
        );
        let request = Json::Object(
            body::object_from_map(request_body)
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Typesafe, source))?,
        );
        $leaves.typesafe(&TypesafePassthroughInput {
            logging_obj,
            response_body: &parsed_body,
            request_body: &request,
            custom_llm_provider: custom_llm_provider.unwrap_or_default(),
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
        })
    }};
}

pub(crate) use shape_typesafe;
