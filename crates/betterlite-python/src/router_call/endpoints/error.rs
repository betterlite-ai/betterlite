use crate::router_call::convert::{ConvertError, NativeErrorPayload};
use crate::router_call::error::native;
use betterlite_sdk::router_batch_retrieve::BatchRetrieveError as Retrieve;
use betterlite_sdk::router_call_contract::error::GenericError;
use pyo3::prelude::*;
#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error(transparent)]
    Convert(#[from] ConvertError),
    #[error(transparent)]
    Call(#[from] GenericError),
    // boxed, since the router error it can hold would push every Result of this module past result_large_err's limit
    #[error(transparent)]
    Retrieve(Box<Retrieve>),
}
impl From<Retrieve> for Error {
    fn from(source: Retrieve) -> Self {
        Self::Retrieve(Box::new(source))
    }
}
impl From<Error> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: Error) -> Self {
        error.into_exception(false)
    }
}
impl Error {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn into_exception(self, direct_sdk: bool) -> PyErr {
        let payload = match self {
            Self::Convert(conversion) => return PyErr::from(conversion),
            Self::Call(call) => NativeErrorPayload::from_endpoint_error(&call, direct_sdk),
            Self::Retrieve(retrieve) => match *retrieve {
                Retrieve::Attempt(call) => {
                    NativeErrorPayload::from_endpoint_error(&call, direct_sdk)
                }
                Retrieve::Models(models) => NativeErrorPayload::from_router_error(&models.0),
                Retrieve::Healthy(healthy) => NativeErrorPayload::from_router_error(&healthy.0),
                other @ (Retrieve::Empty | Retrieve::NoBatch | Retrieve::MissingModel(_)) => {
                    NativeErrorPayload::plain("Exception", other.to_string())
                }
            },
        };
        native(payload)
    }
}
