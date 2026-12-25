use betterlite_http::proxy::UpstreamResponse;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use http::HeaderMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;

// the main.py arm a credential stage answers for, since one host reads other names for chat and for embeddings
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Chat,
    Embedding,
}

// the key and base the call already carries; Python's `or` skips "", so an empty value reads as unset
#[derive(Debug, Clone, Copy)]
pub struct Passed<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
}

impl<'call> From<&'call Deployment> for Passed<'call> {
    fn from(deployment: &'call Deployment) -> Self {
        Self {
            api_key: deployment
                .api_key
                .as_ref()
                .filter(|key| !key.expose_secret().is_empty()),
            api_base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        }
    }
}

// what a stage answered; SecretString's Debug redacts the key, and a field left None keeps the deployment's own value
#[derive(Debug)]
pub struct Resolved {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
}

impl Resolved {
    pub fn apply(self, deployment: &mut Deployment) {
        if let Some(api_key) = self.api_key {
            deployment.api_key = Some(api_key);
        }
        if let Some(api_base) = self.api_base {
            deployment.api_base = api_base;
        }
    }
}

// main.py's two readers: get_secret turns "true" into a bool the str slot refuses, get_secret_str answers None for one
#[derive(Debug, Clone, Copy)]
pub enum Read {
    Secret(&'static str),
    SecretStr(&'static str),
}

impl Read {
    // the variable's live answer through the reader its main.py arm calls, a failed read answering read_failure
    pub async fn value(
        self,
        secrets: &LiveSecrets,
    ) -> Result<Option<SecretString>, OperationError> {
        match self {
            Self::Secret(name) => secrets.secret_text(name).await.map_err(read_failure),
            Self::SecretStr(name) => secrets.secret_str(name).await.map_err(|source| {
                read_failure(SecretTextError::Lookup {
                    name: name.to_owned(),
                    source,
                })
            }),
        }
    }
}

// a 500 whose message and log line name the variable and never carry a value or a manager answer
#[must_use]
pub fn read_failure(error: SecretTextError) -> OperationError {
    let message = match error {
        SecretTextError::NotText { name } => {
            format!("{name} holds a boolean where a text value belongs")
        }
        SecretTextError::Lookup { name, .. } => {
            format!("{name} could not be read through the secret lookup")
        }
    };
    tracing::error!("{message}");
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: 500,
            headers: HeaderMap::new(),
            body: message.into_bytes(),
        }),
    }
}
