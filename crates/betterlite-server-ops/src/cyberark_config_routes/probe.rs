use betterlite_secret_managers::{
    cyberark::CyberArkSettings,
    secret_read_dispatch::http_transport::{
        DEFAULT_TIMEOUT, HttpMethod, HttpRequest, MAX_RESPONSE_BYTES, RequestHeader,
        TlsVerification,
    },
};
use secrecy::SecretString;

pub(super) fn whoami_request(
    settings: &CyberArkSettings,
    authorization: SecretString,
) -> HttpRequest {
    HttpRequest {
        method: HttpMethod::Get,
        url: format!("{}/whoami", settings.api_base),
        headers: vec![("authorization", RequestHeader::Secret(authorization))],
        body: None,
        timeout: DEFAULT_TIMEOUT,
        follow_redirects: false,
        tls: if settings.verify_tls {
            TlsVerification::Enabled
        } else {
            TlsVerification::Disabled
        },
        certificate: None,
        max_response_bytes: MAX_RESPONSE_BYTES,
    }
}
