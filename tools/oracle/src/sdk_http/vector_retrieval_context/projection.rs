use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::vector_retrieval_context::HookError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_server_ops::vector_retrieval_guardrails::ScanError;

use super::super::error::SdkHttpError;
use super::super::result::Failure;

pub(super) fn project(error: HookError<ScanError>) -> Result<Failure, SdkHttpError> {
    match error {
        HookError::Search(failure) => Ok(Failure {
            class: "VectorStoreSearchError".to_owned(),
            status: failure.status,
            kind: Some(Some(failure.kind.to_owned())),
            param: Some(failure.param),
            code: Some(Some(failure.code.to_owned())),
            message: failure.message,
        }),
        HookError::Guardrail(ScanError::Apply(source)) => {
            let GuardrailFailure::HttpObject { status, mut detail } = *source else {
                return Err(SdkHttpError::Unprojected(source.to_string()));
            };
            detail.shift_remove("guardrail_name");
            detail.shift_remove("guardrail_mode");
            detail.insert(
                "status".to_owned(),
                GuardrailValue::UnsignedInteger(u64::from(status)),
            );
            serde_json::to_value(detail)
                .and_then(serde_json::from_value)
                .map_err(SdkHttpError::Serialize)
        }
        HookError::Guardrail(source) => Err(SdkHttpError::Unprojected(source.to_string())),
        HookError::Log(source) => Err(SdkHttpError::Serialize(source)),
    }
}
