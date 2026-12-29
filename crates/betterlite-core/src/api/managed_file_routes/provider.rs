use betterlite_auth::auth_model_lists::providers::is_declared_provider;
use betterlite_error::proxy_exception::ProxyException;

use crate::api::executed_batch_input::row::batch_error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider<'name> {
    Model(&'name str),
    Path(&'name str),
    Hint(&'name str),
}

impl<'name, Name: AsRef<str> + ?Sized> From<&'name Name> for Provider<'name> {
    fn from(name: &'name Name) -> Self {
        Self::Hint(name.as_ref())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("'{}' is not a valid LlmProviders", .0.name())]
pub struct Rejected<'name>(Provider<'name>);

impl<'name> Provider<'name> {
    #[must_use]
    pub const fn name(self) -> &'name str {
        match self {
            Self::Model(name) | Self::Path(name) | Self::Hint(name) => name,
        }
    }

    pub fn validate(self) -> Result<(), Rejected<'name>> {
        if is_declared_provider(self.name()) {
            Ok(())
        } else {
            Err(Rejected(self))
        }
    }
}

impl Rejected<'_> {
    #[must_use]
    pub fn exception(&self) -> Box<ProxyException> {
        let failure = match self.0 {
            Provider::Path(name) => batch_error(400, &format!("Unknown file provider '{name}'")),
            Provider::Model(_) | Provider::Hint(_) => batch_error(500, &self.to_string()),
        };
        Box::new(failure)
    }
}
