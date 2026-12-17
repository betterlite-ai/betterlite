use crate::operation::OperationError;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::envelope::WireField;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::vertex_errors::map_vertex_exception;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::image_generation::reply::ImageReplyError;

use super::ImageError;

impl ImageError {
    #[must_use]
    pub fn failure(&self) -> ImageRouteFailure {
        match self {
            Self::Operation(OperationError::Provider { response }) => {
                vertex_failure(response.status, &decode_replacing_invalid(&response.body))
            }
            Self::Operation(OperationError::Timeout) => fallback_failure(408, self.to_string()),
            Self::Operation(OperationError::Http { source }) => {
                if matches!(
                    source,
                    TransportError::ConnectTimeout(_) | TransportError::Deadline(_)
                ) {
                    fallback_failure(408, self.to_string())
                } else {
                    fallback_failure(500, self.to_string())
                }
            }
            Self::Reply(ImageReplyError::ResponseObject { status, message }) => {
                fallback_failure(*status, message.clone())
            }
            Self::Operation(_)
            | Self::Reply(_)
            | Self::Url(_)
            | Self::Headers(_)
            | Self::Identity(_)
            | Self::Imagen(_)
            | Self::ImagenEdit(_)
            | Self::Gemini(_)
            | Self::GeminiEdit(_)
            | Self::Encode(_) => fallback_failure(500, self.to_string()),
        }
    }
}

fn vertex_failure(status: u16, text: &str) -> ImageRouteFailure {
    let facts = ProviderErrorFacts {
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: None,
        body: None,
        headers: None,
        response: None,
        litellm_response_headers: None,
        request: None,
    };
    let Some(class) = map_vertex_exception(&facts, text, "vertex_ai", None) else {
        return fallback_failure(status, text.to_owned());
    };
    let meta = class.metadata();
    let error_type = match &meta.error_type {
        WireField::Text(name) if name != "None" => name.clone(),
        WireField::Missing(_) | WireField::Null | WireField::Text(_) => {
            openai_error_type_for(meta.status_code).to_owned()
        }
    };
    let param = match &meta.param {
        WireField::Text(name) if name != "None" => Some(name.clone()),
        WireField::Missing(_) | WireField::Null | WireField::Text(_) => None,
    };
    ImageRouteFailure {
        status: meta.status_code,
        error_type: Some(error_type),
        param,
        code: Some(meta.code),
        message: text.to_owned(),
    }
}

fn fallback_failure(status: u16, message: String) -> ImageRouteFailure {
    ImageRouteFailure {
        status,
        error_type: Some(openai_error_type_for(status).to_owned()),
        param: None,
        code: Some(status.to_string()),
        message,
    }
}
