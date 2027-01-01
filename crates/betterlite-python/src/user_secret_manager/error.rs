use betterlite_pyhost::call_error::PythonError;
use serde::de::value::Error as NameError;
use tokio::task::JoinError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum UserManagerError {
    #[error("betterlite's {attribute} could not be read: {source}")]
    Attribute {
        attribute: &'static str,
        #[source]
        source: PythonError,
    },
    #[error("_key_management_system's value {value:?} is no KeyManagementSystem value")]
    System {
        value: String,
        #[source]
        source: NameError,
    },
    #[error("_key_management_settings.model_dump_json() is no KeyManagementSettings dump")]
    Settings {
        #[source]
        source: serde_json::Error,
    },
    #[error("the class of secret_manager_client could not be read: {source}")]
    Client {
        #[source]
        source: PythonError,
    },
    #[error("the secret manager's {method} raised {source}")]
    Raised {
        method: &'static str,
        #[source]
        source: PythonError,
    },
    #[error("the secret manager's {method} answered {type_name}, where {expected} belongs")]
    Answer {
        method: &'static str,
        type_name: String,
        expected: &'static str,
    },
    #[error("the secret manager's read task failed")]
    Task {
        #[source]
        source: JoinError,
    },
    #[error("the secret manager's read task did not start")]
    TaskMissing,
}
