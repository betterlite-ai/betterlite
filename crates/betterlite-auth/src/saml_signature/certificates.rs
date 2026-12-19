use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::saml_provider::settings::MergedSettings;

use super::rejection::ResponseRejection;

const PEM_MARKERS: [&str; 2] = ["-----BEGIN ", "-----END "];

// python3-saml's x509certMulti.signing when it is non-empty, else x509cert, as DER bytes
pub fn signing_certificates(settings: &MergedSettings) -> Result<Vec<Vec<u8>>, ResponseRejection> {
    let multiple = settings
        .idp
        .x509_cert_multi
        .as_ref()
        .and_then(|multi| multi.signing.as_ref())
        .filter(|signing| !signing.is_empty());
    let configured: Vec<&str> = multiple.map_or_else(
        || {
            settings
                .idp
                .x509_cert
                .as_deref()
                .filter(|certificate| !certificate.is_empty())
                .into_iter()
                .collect()
        },
        |signing| signing.iter().map(String::as_str).collect(),
    );
    if configured.is_empty() {
        return Err(ResponseRejection::NoSigningCertificate);
    }
    configured
        .iter()
        .map(|certificate| decode_certificate(certificate))
        .collect()
}

fn decode_certificate(certificate: &str) -> Result<Vec<u8>, ResponseRejection> {
    let mut body = String::new();
    for line in certificate.lines() {
        let trimmed = line.trim();
        if PEM_MARKERS.iter().any(|marker| trimmed.starts_with(marker)) {
            continue;
        }
        body.extend(
            trimmed
                .chars()
                .filter(|character| !character.is_whitespace()),
        );
    }
    STANDARD
        .decode(body)
        .map_err(|_error| ResponseRejection::InvalidCertificate)
}

mod tests;
