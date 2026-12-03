use super::Builder;
use crate::auth::auth_identity::StageFailure;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ValidationFailure;
use std::fmt::Display;

impl Builder<'_> {
    pub(super) fn failure<M>(&self, message: M) -> StageFailure
    where
        M: Display,
    {
        self.failed(AuthFailure::Other {
            message: message.to_string(),
            param: None,
        })
    }

    pub(super) fn failed(&self, source: AuthFailure) -> StageFailure {
        StageFailure::ResolvedKey(Box::new(ValidationFailure {
            source: Box::new(source),
            identity: None,
            request_data: self.body.clone(),
        }))
    }
}
