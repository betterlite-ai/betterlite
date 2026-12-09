use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json;

use crate::api::assistant_dispatch::body::AssistantBodyError;
use crate::api::request_intake::IntakeFailure;

use super::ExceptionView;

// orjson.loads's failures reach the route's except as the decoder's own exception
pub(crate) fn body_decode_exception(error: &AssistantBodyError) -> ExceptionView {
    match error {
        AssistantBodyError::Limits(limit) => {
            let fields = limit.fields();
            ExceptionView {
                message: error.to_string(),
                error_type: WireField::Text(fields.error_type.to_owned()),
                param: WireField::Text(fields.param.to_owned()),
                code: WireField::Text(fields.code.to_owned()),
                status: Some(fields.status),
                detail: None,
            }
        }
        AssistantBodyError::Invalid(_) | AssistantBodyError::NonFiniteNumber => {
            ExceptionView::plain(error.to_string())
        }
    }
}

// add_litellm_data_to_request calls data.pop first, so a body that is not an object is this AttributeError
pub(crate) fn attribute_error(value: &Json) -> ExceptionView {
    let kind = match value {
        Json::Null => "NoneType",
        Json::Bool(_) => "bool",
        Json::Number(number) if number.is_f64() => "float",
        Json::Number(_) => "int",
        Json::Text(_) => "str",
        Json::List(_) => "list",
        Json::Object(_) => "dict",
    };
    ExceptionView::plain(format!("'{kind}' object has no attribute 'pop'"))
}

// the shared request preparation raises FastAPI's HTTPException, whose detail is the message
pub(crate) fn intake_exception(failure: &IntakeFailure) -> ExceptionView {
    ExceptionView::http(failure.message.clone(), failure.status.as_u16())
}

// raise HTTPException(status_code=500, detail={"error": CommonProxyErrors.no_llm_router.value})
pub(crate) fn no_router_exception() -> ExceptionView {
    ExceptionView::http(
        String::from("{'error': 'No models configured on proxy'}"),
        500,
    )
}
