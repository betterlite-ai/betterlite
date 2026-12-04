use super::super::messages_native_execute::error::{MessagesExecuteError, RaisedException};

// An exception the interceptor raises, in the terms the dispatch boundary renders.
pub(crate) fn raised(class: &str, message: String) -> MessagesExecuteError {
    let exception = RaisedException {
        class: class.to_owned(),
        message,
        status: None,
        kind: None,
        param: None,
        code: None,
    };
    MessagesExecuteError::Raised(Box::new(exception))
}
