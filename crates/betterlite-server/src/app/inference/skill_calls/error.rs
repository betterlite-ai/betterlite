use betterlite_error::envelope::WireField;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_error::proxy_exception::openai_error_type_for;
use std::collections::BTreeMap;
use thiserror::Error;
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct SkillCallError {
    pub class: ErrorClass,
    pub status: u16,
    pub error_type: String,
    pub message: String,
    pub headers: BTreeMap<String, String>,
}
impl SkillCallError {
    #[must_use]
    pub fn from_class(class: ErrorClass) -> Self {
        let metadata = class.metadata();
        let status = if (400_u16..=599_u16).contains(&metadata.status_code) {
            metadata.status_code
        } else {
            500_u16
        };
        let error_type = match metadata.error_type {
            WireField::Text(text) if text != "None" => text,
            WireField::Text(_) | WireField::Missing(_) | WireField::Null => {
                openai_error_type_for(status).to_owned()
            }
        };
        let message = class_message(&class);
        Self {
            class,
            status,
            error_type,
            message,
            headers: metadata.allowed_response_headers,
        }
    }
    // the headers the provider answered with replace the class's allowed ones
    #[must_use]
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        if !headers.is_empty() {
            self.headers = headers;
        }
        self
    }

    #[must_use]
    pub fn field(provider: &str, name: &str) -> Self {
        let mut details = ResponseDetails::for_provider(
            format!("the {name} field does not have the declared type"),
            None,
            provider,
        );
        details.body_param = Some(name.to_owned());
        Self::from_class(ErrorClass::BadRequest(Box::new(details)))
    }
    #[must_use]
    pub fn internal(message: String) -> Self {
        Self::from_class(ErrorClass::InternalServer(Box::new(ErrorContext {
            message,
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        })))
    }
}
