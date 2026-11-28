#![cfg(test)]

use betterlite_config::saml_provider::SamlFlag;

use super::signing_certificates;
use crate::saml_provider::idp_metadata::{IdpSettings, X509CertMulti};
use crate::saml_provider::settings::MergedSettings;
use crate::saml_signature::rejection::ResponseRejection;

const DER: [u8; 3] = [0, 1, 2];

fn settings(cert: Option<&str>, signing: Option<&[&str]>) -> MergedSettings {
    MergedSettings {
        strict: SamlFlag(true),
        sp_entity_id: "https://proxy.example/sso/saml/metadata".to_owned(),
        acs_url: "https://proxy.example/sso/saml/callback".to_owned(),
        name_id_format: "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress".to_owned(),
        want_assertions_signed: SamlFlag(true),
        want_messages_signed: SamlFlag(false),
        authn_requests_signed: SamlFlag(false),
        idp: IdpSettings {
            entity_id: Some("https://idp.example/metadata".to_owned()),
            sso_url: Some("https://idp.example/sso".to_owned()),
            slo_url: None,
            x509_cert: cert.map(str::to_owned),
            x509_cert_multi: signing.map(|signing| X509CertMulti {
                signing: Some(signing.iter().map(|value| (*value).to_owned()).collect()),
                encryption: None,
            }),
            name_id_format: None,
            want_authn_requests_signed: None,
        },
    }
}

#[test]
fn a_multiple_signing_list_wins_over_the_single_certificate() {
    let settings = settings(
        Some("not base64 at all"),
        Some(&[
            "AAEC",
            "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----",
        ]),
    );
    let certificates = signing_certificates(&settings).unwrap();
    assert_eq!(certificates, vec![DER.to_vec(), DER.to_vec()]);
}

#[test]
fn an_empty_multiple_signing_list_falls_back_to_the_single_certificate() {
    let certificates = signing_certificates(&settings(Some("A A E C"), Some(&[]))).unwrap();
    assert_eq!(certificates, vec![DER.to_vec()]);
}

#[test]
fn no_configured_certificate_is_refused() {
    assert_eq!(
        signing_certificates(&settings(None, None)),
        Err(ResponseRejection::NoSigningCertificate)
    );
    assert_eq!(
        signing_certificates(&settings(Some(""), Some(&[]))),
        Err(ResponseRejection::NoSigningCertificate)
    );
}

#[test]
fn a_certificate_that_is_not_base64_is_refused() {
    assert_eq!(
        signing_certificates(&settings(
            Some("-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----"),
            None
        )),
        Err(ResponseRejection::InvalidCertificate)
    );
}
