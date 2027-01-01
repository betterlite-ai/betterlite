use std::convert::identity;
use std::io;
use std::sync::Arc;

use betterlite_pyhost::call_error::PythonError;
use betterlite_secret_managers::aws_kms::AwsKmsError;
use betterlite_secret_managers::google_kms::GoogleKmsError;
use betterlite_secret_managers::google_secret_manager::GoogleSecretManagerError;
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    AwsKmsClient, AzureKeyVaultClient, AzureKeyVaultError, AzureSecret, GoogleKmsClient,
    GoogleKmsDecryptRequest, GoogleSecretManagerClient, ManagerSecretReader, ReaderFuture,
};
use futures_util::TryFutureExt as _;
use pyo3::types::{PyAnyMethods as _, PyBytes, PyBytesMethods as _, PyDict, PyDictMethods as _};
use pyo3::{Bound, Py, PyAny, PyResult, Python};
use secrecy::SecretString;
use tokio::task::JoinSet;

use super::error::UserManagerError;

const AZURE_READ: &str = "get_secret";
const GOOGLE_SECRET_READ: &str = "get_secret_from_google_secret_manager";
const SYNC_READ: &str = "sync_read_secret";
const DECRYPT: &str = "decrypt";

// the user's secret_manager_client, called with the method and arguments LiteLLM's handler uses for its branch
#[derive(Clone)]
pub(crate) struct PythonClient {
    pub(crate) object: Arc<Py<PyAny>>,
    pub(crate) kms_resource_name: Option<String>,
}

// what each branch of LiteLLM's handler hands the object and which part of the answer it reads
enum Call {
    Azure(String),
    GoogleSecret(String),
    Reader(String),
    GoogleKms(Vec<u8>),
    AwsKms(Vec<u8>),
}

type Decode<T> = fn(&'static str, &Bound<'_, PyAny>) -> Result<T, UserManagerError>;

impl PythonClient {
    fn answer<'py>(
        &self,
        py: Python<'py>,
        call: &Call,
    ) -> Result<(&'static str, Bound<'py, PyAny>), UserManagerError> {
        let object = self.object.bind(py);
        let keywords = PyDict::new(py);
        let (method, answer) = match call {
            Call::Azure(name) => (
                AZURE_READ,
                object
                    .call_method1(AZURE_READ, (name.as_str(),))
                    .and_then(|secret| secret.getattr("value")),
            ),
            Call::GoogleSecret(name) => (
                GOOGLE_SECRET_READ,
                object.call_method1(GOOGLE_SECRET_READ, (name.as_str(),)),
            ),
            Call::Reader(name) => (
                SYNC_READ,
                keywords
                    .set_item("secret_name", name.as_str())
                    .and_then(|()| object.call_method(SYNC_READ, (), Some(&keywords))),
            ),
            // LiteLLM passes _google_kms_resource_name as it is, so an unset one reaches the client as None
            Call::GoogleKms(ciphertext) => {
                let fields = PyDict::new(py);
                let plaintext = fields
                    .set_item("name", self.kms_resource_name.as_deref())
                    .and_then(|()| fields.set_item("ciphertext", PyBytes::new(py, ciphertext)))
                    .and_then(|()| keywords.set_item("request", &fields))
                    .and_then(|()| object.call_method(DECRYPT, (), Some(&keywords)))
                    .and_then(|response| response.getattr("plaintext"));
                (DECRYPT, plaintext)
            }
            Call::AwsKms(blob) => (
                DECRYPT,
                keywords
                    .set_item("CiphertextBlob", PyBytes::new(py, blob))
                    .and_then(|()| object.call_method(DECRYPT, (), Some(&keywords)))
                    .and_then(|response| response.get_item("Plaintext")),
            ),
        };
        raised(py, method, answer).map(|value| (method, value))
    }

    // the user's method is sync and holds the GIL while it runs, so it runs on the blocking pool
    fn blocking<T, E>(
        &self,
        call: Call,
        decode: Decode<T>,
        fail: fn(io::Error) -> E,
    ) -> SecretFuture<'_, T, E>
    where
        T: Send + 'static,
        E: 'static,
    {
        let client = self.clone();
        Box::pin(async move {
            let mut tasks = JoinSet::new();
            tasks.spawn_blocking(move || {
                Python::attach(|py| {
                    let (method, answer) = client.answer(py, &call)?;
                    decode(method, &answer)
                })
            });
            let answer = match tasks.join_next().await {
                Some(Ok(answer)) => answer,
                Some(Err(source)) => Err(UserManagerError::Task { source }),
                None => Err(UserManagerError::TaskMissing),
            };
            answer.map_err(|error| fail(io::Error::other(error)))
        })
    }
}

impl AzureKeyVaultClient for PythonClient {
    fn get_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> SecretFuture<'borrowed, AzureSecret, AzureKeyVaultError> {
        let call = Call::Azure(secret_name.to_owned());
        let read = self.blocking(call, answer_text, AzureKeyVaultError::Transport);
        Box::pin(read.map_ok(|value| AzureSecret { value }))
    }
}

impl GoogleKmsClient for PythonClient {
    fn resource_name(&self) -> &str {
        self.kms_resource_name.as_deref().unwrap_or_default()
    }

    fn decrypt<'borrowed>(
        &'borrowed self,
        request: GoogleKmsDecryptRequest<'borrowed>,
    ) -> SecretFuture<'borrowed, Vec<u8>, GoogleKmsError> {
        let call = Call::GoogleKms(request.ciphertext.to_vec());
        self.blocking(call, answer_bytes, GoogleKmsError::Transport)
    }
}

impl AwsKmsClient for PythonClient {
    fn decrypt<'borrowed>(
        &'borrowed self,
        ciphertext_blob: &'borrowed [u8],
    ) -> SecretFuture<'borrowed, Vec<u8>, AwsKmsError> {
        let call = Call::AwsKms(ciphertext_blob.to_vec());
        self.blocking(call, answer_bytes, AwsKmsError::Client)
    }
}

impl GoogleSecretManagerClient for PythonClient {
    // ast-grep-ignore: no-long-names
    fn get_secret_from_google_secret_manager<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, GoogleSecretManagerError> {
        let call = Call::GoogleSecret(secret_name.to_owned());
        self.blocking(call, answer_text, GoogleSecretManagerError::Request)
    }
}

// Vault and CyberArk: a failed read is None, and the dispatch's missing-secret error sends the name to the environment
impl ManagerSecretReader for PythonClient {
    fn read_secret<'call>(&'call self, secret_name: &'call str) -> ReaderFuture<'call> {
        let call = Call::Reader(secret_name.to_owned());
        let read = self.blocking(call, answer_text, identity);
        Box::pin(read.unwrap_or_else(|error| {
            tracing::error!(error = %error, "the secret manager read failed");
            None
        }))
    }
}

pub(super) fn raised<T>(
    py: Python<'_>,
    method: &'static str,
    result: PyResult<T>,
) -> Result<T, UserManagerError> {
    result.map_err(|error| UserManagerError::Raised {
        method,
        source: PythonError::from_pyerr(py, &error),
    })
}

// a str answer is the secret and None is None; the answer of another type is named by its type, never its value
pub(super) fn answer_text(
    method: &'static str,
    answer: &Bound<'_, PyAny>,
) -> Result<Option<SecretString>, UserManagerError> {
    if answer.is_none() {
        return Ok(None);
    }
    answer
        .extract::<String>()
        .map(|text| Some(SecretString::from(text)))
        .map_err(|_not_text| UserManagerError::Answer {
            method,
            type_name: answer.get_type().to_string(),
            expected: "str or None",
        })
}

fn answer_bytes(
    method: &'static str,
    answer: &Bound<'_, PyAny>,
) -> Result<Vec<u8>, UserManagerError> {
    match answer.cast::<PyBytes>() {
        Ok(bytes) => Ok(bytes.as_bytes().to_vec()),
        Err(_not_bytes) => Err(UserManagerError::Answer {
            method,
            type_name: answer.get_type().to_string(),
            expected: "bytes",
        }),
    }
}
