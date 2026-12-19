use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redact::structured::REDACTED;

pub struct AlertRedactor {
    inner: Option<Redactor>,
}

impl AlertRedactor {
    #[must_use]
    pub fn new(minimum_custom_key_length: usize) -> Self {
        Self {
            inner: Redactor::new(minimum_custom_key_length).ok(),
        }
    }

    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        self.inner.as_ref().map_or_else(
            || REDACTED.to_owned(),
            |redactor| redactor.redact_string(text),
        )
    }
}

impl Default for AlertRedactor {
    fn default() -> Self {
        Self::new(MINIMUM_CUSTOM_KEY_LENGTH)
    }
}
