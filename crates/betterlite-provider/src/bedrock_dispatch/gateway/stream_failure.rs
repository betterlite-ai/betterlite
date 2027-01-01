use betterlite_error::{
    aws_errors::bedrock::{BedrockExceptionInput, map_bedrock_exception},
    envelope::{ErrorObject, ErrorResponse, WireField},
};

#[derive(Debug)]
pub struct StreamFailure {
    pub status: u16,
    pub body: ErrorResponse,
}

// The streaming ProxyException uses the mapped exception's nullable type directly.
#[must_use]
pub fn stream_error(provider: &str, model: &str, status: u16, message: &str) -> StreamFailure {
    let input = BedrockExceptionInput {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.to_owned(),
        status_code: Some(status),
    };
    let (code, error_type) =
        map_bedrock_exception(&input).map_or((status, WireField::Null), |class| {
            let metadata = class.metadata();
            (metadata.status_code, metadata.error_type)
        });
    let error = ErrorObject {
        message: "Bedrock stream failed".to_owned(),
        error_type,
        param: WireField::Null,
        code: WireField::Text(code.to_string()),
    };
    StreamFailure {
        status: code,
        body: ErrorResponse { error },
    }
}
