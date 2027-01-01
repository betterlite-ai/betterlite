use std::collections::BTreeMap;

use betterlite_provider::api::fine_tuning_dispatch::failure::{
    ClassResponse, FailureView, TuningFailure, dispatch_view, failure_view,
};
use pyo3::exceptions::PyValueError;

use super::super::error::{Failure, Raised, WireError};

// the binding's answer for the class the provider crate decides: the Failure JSON, or a plain ValueError
fn raised(view: FailureView) -> Raised {
    match view {
        FailureView::Class(class) => {
            let sdk_body = class
                .response
                .as_ref()
                .and_then(ClassResponse::sdk_fields)
                .cloned();
            let response_headers = class
                .response
                .as_ref()
                .map(|response| response.headers.clone());
            let (body, headers, llm_provider, model, wire) = class.response.map_or_else(
                || (None, BTreeMap::new(), None, None, None),
                |response| {
                    (
                        Some(response.body),
                        response.headers,
                        response.llm_provider,
                        response.model,
                        response.provider.map(|(_, wire)| wire),
                    )
                },
            );
            Raised::Failure(Box::new(Failure {
                kind: class.class.to_owned(),
                message: class.message,
                status_code: class.status,
                llm_provider,
                model,
                body,
                wire,
                headers,
                response_headers,
                sdk_body,
            }))
        }
        FailureView::ValueError(message) => {
            Raised::Python(Box::new(PyValueError::new_err(message)))
        }
    }
}

pub(crate) fn wire_failure(source: WireError) -> Raised {
    match source {
        WireError::Dispatch(dispatch) => raised(dispatch_view(&dispatch)),
        WireError::Proxy { .. } | WireError::Config { .. } | WireError::Client { .. } => {
            Raised::Failure(Box::new(Failure {
                kind: "Exception".to_owned(),
                message: source.to_string(),
                status_code: None,
                llm_provider: None,
                model: None,
                body: None,
                wire: None,
                headers: BTreeMap::new(),
                response_headers: None,
                sdk_body: None,
            }))
        }
    }
}

// One place maps every fine-tuning failure, so the create, read and cancel paths cannot drift apart.
impl From<TuningFailure> for Raised {
    fn from(outcome: TuningFailure) -> Self {
        raised(failure_view(&outcome))
    }
}
