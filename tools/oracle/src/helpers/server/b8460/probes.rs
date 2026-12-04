use super::wire::{PlainHeaders, expose_headers};
use betterlite_mcp::credentials::{CredentialError, Request, ResolvedAuth};
use betterlite_mcp::faults::list_outcomes::{ListFailure, ListFailureKind, UpstreamResponseView};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_redact::secret::Redactor;
use betterlite_server::mcp::debug::preview::upstream::{
    BodyState, UpstreamFailure, UpstreamResponse,
};
use betterlite_server::mcp::upstream_auth::failures::{
    materialize_auth_headers, upstream_auth_failure, upstream_failure_suffix,
};
use http::{HeaderMap, StatusCode};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Materialized {
    pub(super) name: Option<String>,
    pub(super) value: Option<SecretString>,
}
impl ResolvedAuth for Materialized {
    fn authenticate(&self, mut request: Request) -> Result<Request, CredentialError> {
        if let (Some(name), Some(value)) = (&self.name, &self.value) {
            request
                .headers
                .insert(name.clone(), value.expose_secret().to_owned());
        }
        Ok(request)
    }
    fn close(&self) {}
    fn header_name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

pub(super) fn materialized(
    input: Option<&Materialized>,
) -> Result<Option<PlainHeaders>, Box<HelperError>> {
    let credential: Option<&dyn ResolvedAuth> = input.map(|auth| -> &dyn ResolvedAuth { auth });
    let values = materialize_auth_headers(credential).or_value_error()?;
    Ok(expose_headers(values.as_ref()))
}

struct Failure(Option<UpstreamResponse>);
impl UpstreamFailure for Failure {
    fn response(&self) -> Option<&UpstreamResponse> {
        self.0.as_ref()
    }
    fn cause(&self) -> Option<&dyn UpstreamFailure> {
        None
    }
}

pub(super) fn failure(
    status: Option<u16>,
) -> Result<(Option<(u16, Option<String>)>, String), Box<HelperError>> {
    let response = status
        .map(|value| {
            StatusCode::from_u16(value).map(|code| UpstreamResponse {
                status: code,
                headers: HeaderMap::new(),
                body: BodyState::NotRead,
                request: None,
                captured: None,
            })
        })
        .transpose()
        .or_value_error()?;
    let captured = Failure(response);
    let redactor = Redactor::new(16).or_value_error()?;
    let view = ListFailure {
        kind: ListFailureKind::Other,
        responses: status
            .map(|value| UpstreamResponseView {
                status: value,
                www_authenticate: None,
            })
            .into_iter()
            .collect(),
    };
    Ok((
        upstream_auth_failure(&view)
            .map(|challenge| (challenge.status, challenge.www_authenticate)),
        upstream_failure_suffix(&captured, &redactor),
    ))
}
