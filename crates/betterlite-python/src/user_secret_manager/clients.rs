use std::io;

use betterlite_pyhost::call_error::PythonError;
use betterlite_secret_managers::aws_kms::AwsKmsError;
use betterlite_secret_managers::google_kms::GoogleKmsError;
use betterlite_secret_managers::google_secret_manager::GoogleSecretManagerError;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    AwsKmsClient, AzureKeyVaultClient, AzureKeyVaultError, AzureSecret, GoogleKmsClient,
    GoogleKmsDecryptRequest, GoogleSecretManagerClient, SyncSecretReader,
};
use pyo3::types::{PyAnyMethods as _, PyBytes, PyBytesMethods as _, PyDict, PyDictMethods as _};
use pyo3::{Bound, Py, PyAny, PyResult, Python};
use secrecy::SecretString;

use super::error::UserManagerError;

const GOOGLE_SECRET_READ: &str = "get_secret_from_google_secret_manager";
const SYNC_READ: &str = "sync_read_secret";

// the user's secret_manager_client, called with the method and arguments LiteLLM's handler uses for its branch
pub(crate) struct PythonClient {
    pub(crate) object: Py<PyAny>,
    pub(crate) kms_resource_name: Option<String>,
}

impl AzureKeyVaultClient for PythonClient {
    fn get_secret(&self, secret_name: &str) -> Result<AzureSecret, AzureKeyVaultError> {
        Python::attach(|py| {
            let secret = self
                .object
                .bind(py)
                .call_method1("get_secret", (secret_name,))
                .and_then(|answer| answer.getattr("value"));
            answer_text("get_secret", &raised(py, "get_secret", secret)?)
        })
        .map(|value| AzureSecret { value })
        .map_err(|error| AzureKeyVaultError::Transport(io::Error::other(error)))
    }
}

impl GoogleKmsClient for PythonClient {
    fn resource_name(&self) -> &str {
        self.kms_resource_name.as_deref().unwrap_or_default()
    }

    fn decrypt(&self, request: GoogleKmsDecryptRequest<'_>) -> Result<Vec<u8>, GoogleKmsError> {
        // LiteLLM passes _google_kms_resource_name as it is, so an unset one reaches the client as None
        let GoogleKmsDecryptRequest {
            name: _,
            ciphertext,
        } = request;
        Python::attach(|py| {
            let fields = PyDict::new(py);
            let keywords = PyDict::new(py);
            let plaintext = fields
                .set_item("name", self.kms_resource_name.as_deref())
                .and_then(|()| fields.set_item("ciphertext", PyBytes::new(py, ciphertext)))
                .and_then(|()| keywords.set_item("request", &fields))
                .and_then(|()| {
                    self.object
                        .bind(py)
                        .call_method("decrypt", (), Some(&keywords))
                })
                .and_then(|response| response.getattr("plaintext"));
            answer_bytes("decrypt", &raised(py, "decrypt", plaintext)?)
        })
        .map_err(|error| GoogleKmsError::Transport(io::Error::other(error)))
    }
}

impl AwsKmsClient for PythonClient {
    fn decrypt(&self, ciphertext_blob: &[u8]) -> Result<Vec<u8>, AwsKmsError> {
        Python::attach(|py| {
            let keywords = PyDict::new(py);
            let plaintext = keywords
                .set_item("CiphertextBlob", PyBytes::new(py, ciphertext_blob))
                .and_then(|()| {
                    self.object
                        .bind(py)
                        .call_method("decrypt", (), Some(&keywords))
                })
                .and_then(|response| response.get_item("Plaintext"));
            answer_bytes("decrypt", &raised(py, "decrypt", plaintext)?)
        })
        .map_err(|error| AwsKmsError::Client(io::Error::other(error)))
    }
}

impl GoogleSecretManagerClient for PythonClient {
    fn get_secret_from_google_secret_manager(
        &self,
        secret_name: &str,
    ) -> Result<Option<SecretString>, GoogleSecretManagerError> {
        Python::attach(|py| {
            let secret = self
                .object
                .bind(py)
                .call_method1(GOOGLE_SECRET_READ, (secret_name,));
            answer_text(GOOGLE_SECRET_READ, &raised(py, GOOGLE_SECRET_READ, secret)?)
        })
        .map_err(|error| GoogleSecretManagerError::Request(io::Error::other(error)))
    }
}

// Vault and CyberArk: a failed read is None, and the dispatch's missing-secret error sends the name to the environment
impl SyncSecretReader for PythonClient {
    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        let read = Python::attach(|py| {
            let keywords = PyDict::new(py);
            let secret = keywords
                .set_item("secret_name", secret_name)
                .and_then(|()| {
                    self.object
                        .bind(py)
                        .call_method(SYNC_READ, (), Some(&keywords))
                });
            answer_text(SYNC_READ, &raised(py, SYNC_READ, secret)?)
        });
        read.unwrap_or_else(|error| {
            tracing::error!(error = %error, "the secret manager read failed");
            None
        })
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
    answer
        .cast::<PyBytes>()
        .map(|bytes| bytes.as_bytes().to_vec())
        .map_err(|_not_bytes| UserManagerError::Answer {
            method,
            type_name: answer.get_type().to_string(),
            expected: "bytes",
        })
}
