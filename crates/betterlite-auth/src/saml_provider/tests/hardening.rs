use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::saml_provider::SamlFlag;
use betterlite_models::decisions::Json;

use super::{NOW, Recorded, TestMemory, TestTier};
use crate::auth_cache::AuthCache;
use crate::saml_provider::authn_request::authn_request_xml;
use crate::saml_provider::cache::SamlCache as _;
use crate::saml_provider::fetch::FETCH_TIMEOUT_SECONDS;
use crate::saml_provider::idp_metadata::parse::decode_document;
use crate::saml_provider::idp_metadata::{
    IdpMetadataError, IdpSettings, X509CertMulti, extract::decode_saml_metadata,
};
use crate::saml_provider::settings::MergedSettings;
use crate::saml_provider::sp_metadata::validate_sp_metadata;
use crate::saml_provider::verify::{
    SamlResponseVerifier, SamlVerificationError, VerifiedResponse, VerifyRequest,
};
use crate::saml_signature::rejection::ResponseRejection;

#[test]
fn a_child_in_another_namespace_is_not_the_identity_provider() {
    let xml = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:x="urn:example:x" entityID="urn:e"><x:IDPSSODescriptor/><md:IDPSSODescriptor><md:SingleSignOnService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-Redirect" Location="https://md.example/sso"/></md:IDPSSODescriptor></md:EntityDescriptor>"#;
    let idp = decode_saml_metadata(xml.as_bytes()).unwrap().unwrap();
    assert_eq!(idp.sso_url.as_deref(), Some("https://md.example/sso"));
}

#[test]
fn the_element_cap_admits_exactly_a_hundred_thousand_elements() {
    let children = "<md:IDPSSODescriptor/>".repeat(99_999);
    let xml = format!(
        r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata">{children}</md:EntityDescriptor>"#
    );
    assert!(
        decode_saml_metadata(xml.as_bytes())
            .unwrap()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn predefined_entities_decode_and_unknown_ones_are_refused() {
    let xml = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata"><md:IDPSSODescriptor><md:NameIDFormat>a&amp;b</md:NameIDFormat></md:IDPSSODescriptor></md:EntityDescriptor>"#;
    let idp = decode_saml_metadata(xml.as_bytes()).unwrap().unwrap();
    assert_eq!(idp.name_id_format.as_deref(), Some("a&b"));
    let unknown = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata"><md:IDPSSODescriptor><md:NameIDFormat>&nbsp;</md:NameIDFormat></md:IDPSSODescriptor></md:EntityDescriptor>"#;
    let error = decode_saml_metadata(unknown.as_bytes()).unwrap_err();
    assert!(matches!(error, IdpMetadataError::Entity { .. }));
}

#[test]
fn namespace_declarations_are_not_attributes() {
    let xml = r#"<md:EntityDescriptor xmlns="urn:default" xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="urn:e"/>"#;
    let document = decode_document(xml.as_bytes()).unwrap();
    assert_eq!(
        document.attributes,
        vec![(b"entityID".to_vec(), "urn:e".to_owned())]
    );
}

#[test]
fn a_declaration_before_the_root_is_read_and_one_after_it_is_refused() {
    let leading = r#"<?xml version="1.0"?><md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="urn:e"><md:IDPSSODescriptor/></md:EntityDescriptor>"#;
    let idp = decode_saml_metadata(leading.as_bytes()).unwrap().unwrap();
    assert_eq!(idp.entity_id.as_deref(), Some("urn:e"));
    let trailing = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="urn:e"><md:IDPSSODescriptor/></md:EntityDescriptor><?xml version="1.0"?>"#;
    decode_saml_metadata(trailing.as_bytes()).unwrap_err();
}

fn merged(idp: IdpSettings, want_assertions_signed: bool) -> MergedSettings {
    MergedSettings {
        strict: SamlFlag(true),
        sp_entity_id: "https://proxy.example/sso/saml/metadata".to_owned(),
        acs_url: "https://proxy.example/sso/saml/callback".to_owned(),
        name_id_format: "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress".to_owned(),
        want_assertions_signed: SamlFlag(want_assertions_signed),
        want_messages_signed: SamlFlag(false),
        authn_requests_signed: SamlFlag(false),
        idp,
    }
}

fn idp_with(entity_id: Option<&str>) -> IdpSettings {
    IdpSettings {
        entity_id: entity_id.map(str::to_owned),
        sso_url: Some("https://idp.example.com/sso".to_owned()),
        slo_url: None,
        x509_cert: Some("CERT".to_owned()),
        x509_cert_multi: None,
        name_id_format: None,
        want_authn_requests_signed: None,
    }
}

#[test]
fn a_single_logout_url_is_checked_only_when_present_and_not_empty() {
    let invalid = merged(
        IdpSettings {
            slo_url: Some("not a url".to_owned()),
            ..idp_with(Some("urn:example:idp"))
        },
        true,
    );
    assert_eq!(
        invalid.validate(false).unwrap_err().codes,
        vec!["idp_slo_url_invalid"]
    );
    let empty = merged(
        IdpSettings {
            slo_url: Some(String::new()),
            ..idp_with(Some("urn:example:idp"))
        },
        true,
    );
    empty.validate(false).unwrap();
    let valid = merged(
        IdpSettings {
            slo_url: Some("https://idp.example.com/slo".to_owned()),
            ..idp_with(Some("urn:example:idp"))
        },
        true,
    );
    valid.validate(false).unwrap();
}

#[test]
fn an_empty_single_sign_on_url_is_reported_as_missing() {
    let empty = merged(
        IdpSettings {
            sso_url: Some(String::new()),
            ..idp_with(Some("urn:example:idp"))
        },
        true,
    );
    assert_eq!(
        empty.validate(false).unwrap_err().codes,
        vec!["idp_sso_not_found"]
    );
}

#[test]
fn a_single_sign_on_url_without_a_scheme_is_reported_as_invalid() {
    let invalid = merged(
        IdpSettings {
            sso_url: Some("not a url".to_owned()),
            ..idp_with(Some("urn:example:idp"))
        },
        true,
    );
    assert_eq!(
        invalid.validate(false).unwrap_err().codes,
        vec!["idp_sso_url_invalid"]
    );
}

#[test]
fn an_empty_acs_url_is_reported_as_missing() {
    let mut empty = merged(idp_with(Some("urn:example:idp")), true);
    empty.acs_url = String::new();
    assert_eq!(
        empty.validate(false).unwrap_err().codes,
        vec!["sp_acs_not_found"]
    );
}

#[test]
fn an_acs_url_without_a_scheme_is_reported_as_invalid() {
    let mut invalid = merged(idp_with(Some("urn:example:idp")), true);
    invalid.acs_url = "not a url".to_owned();
    assert_eq!(
        invalid.validate(false).unwrap_err().codes,
        vec!["sp_acs_url_invalid"]
    );
}

#[test]
fn a_multiple_certificate_counts_and_no_certificate_is_required_without_the_flags() {
    let multiple = IdpSettings {
        entity_id: Some("urn:example:idp".to_owned()),
        sso_url: Some("https://idp.example.com/sso".to_owned()),
        slo_url: None,
        x509_cert: None,
        x509_cert_multi: Some(X509CertMulti {
            signing: Some(vec!["AA".to_owned()]),
            encryption: None,
        }),
        name_id_format: None,
        want_authn_requests_signed: None,
    };
    merged(multiple, true).validate(false).unwrap();
    let bare = IdpSettings {
        entity_id: Some("urn:example:idp".to_owned()),
        sso_url: Some("https://idp.example.com/sso".to_owned()),
        slo_url: None,
        x509_cert: None,
        x509_cert_multi: None,
        name_id_format: None,
        want_authn_requests_signed: None,
    };
    merged(bare, false).validate(false).unwrap();
}

#[test]
fn a_document_that_expires_exactly_now_is_not_expired() {
    let metadata = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" validUntil="2026-11-30T00:53:20Z" cacheDuration="PT604800S"><md:SPSSODescriptor/></md:EntityDescriptor>"#;
    assert!(validate_sp_metadata(metadata, NOW).codes.is_empty());
}

#[test]
fn a_metadata_root_that_is_not_an_entity_descriptor_is_refused() {
    let metadata = r#"<md:SPSSODescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata"/>"#;
    assert_eq!(
        validate_sp_metadata(metadata, NOW).codes,
        vec!["noEntityDescriptor_xml"]
    );
}

#[test]
fn authn_request_values_are_escaped() {
    let idp = IdpSettings {
        entity_id: Some("urn:example:idp".to_owned()),
        sso_url: Some("https://idp.example.com/sso?a=1&b=2".to_owned()),
        slo_url: None,
        x509_cert: Some("CERT".to_owned()),
        x509_cert_multi: None,
        name_id_format: None,
        want_authn_requests_signed: None,
    };
    let mut settings = merged(idp, true);
    settings.sp_entity_id = "urn:a&b".to_owned();
    let xml = authn_request_xml(&settings, "ONELOGIN_FIXED", NOW).unwrap();
    assert!(xml.contains(r#"Destination="https://idp.example.com/sso?a=1&amp;b=2""#));
    assert!(xml.contains("<saml:Issuer>urn:a&amp;b</saml:Issuer>"));
}

#[test]
fn the_metadata_fetch_timeout_is_ten_seconds() {
    assert_eq!(FETCH_TIMEOUT_SECONDS, 10);
}

#[test]
fn a_partially_filled_identity_provider_is_not_empty() {
    let only_slo = IdpSettings {
        entity_id: None,
        sso_url: None,
        slo_url: Some("https://idp.example.com/slo".to_owned()),
        x509_cert: None,
        x509_cert_multi: None,
        name_id_format: None,
        want_authn_requests_signed: None,
    };
    assert!(!only_slo.is_empty());
    let only_certificates = IdpSettings {
        entity_id: None,
        sso_url: None,
        slo_url: None,
        x509_cert: None,
        x509_cert_multi: Some(X509CertMulti {
            signing: Some(vec!["AA".to_owned()]),
            encryption: None,
        }),
        name_id_format: None,
        want_authn_requests_signed: None,
    };
    assert!(!only_certificates.is_empty());
}

#[test]
fn two_encryption_certificates_keep_the_multiple_certificate_shape() {
    let xml = r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" entityID="urn:x"><md:IDPSSODescriptor><md:KeyDescriptor use="encryption"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>AA</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor><md:KeyDescriptor use="encryption"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>BB</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor></md:IDPSSODescriptor></md:EntityDescriptor>"#;
    let idp = decode_saml_metadata(xml.as_bytes()).unwrap().unwrap();
    assert_eq!(idp.x509_cert, None);
    assert_eq!(
        idp.x509_cert_multi,
        Some(X509CertMulti {
            signing: None,
            encryption: Some(vec!["AA".to_owned(), "BB".to_owned()]),
        })
    );
}

#[tokio::test]
async fn a_cached_idp_settings_is_decoded_from_the_tier() {
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let cached: Json = serde_json::from_str(r#"{"entity_id":"urn:x"}"#).unwrap();
    let cache = AuthCache {
        ordinary: TestTier {
            memory: Arc::new(TestMemory),
            recorded: Arc::clone(&recorded),
            cached: Some(cached.clone()),
        },
        key_objects: TestTier {
            memory: Arc::new(TestMemory),
            recorded: Arc::clone(&recorded),
            cached: Some(cached),
        },
        management_ttl_fallback: 45.0_f64,
    };
    let decoded = cache
        .get_idp_settings("saml_idp_settings:key")
        .await
        .unwrap();
    assert_eq!(
        decoded,
        Some(IdpSettings {
            entity_id: Some("urn:x".to_owned()),
            sso_url: None,
            slo_url: None,
            x509_cert: None,
            x509_cert_multi: None,
            name_id_format: None,
            want_authn_requests_signed: None,
        })
    );
}

pub(super) struct RejectingVerifier;

#[async_trait]
impl SamlResponseVerifier for RejectingVerifier {
    async fn verify(
        &self,
        _request: &VerifyRequest<'_>,
        _settings: &MergedSettings,
        _now: i64,
    ) -> Result<VerifiedResponse, SamlVerificationError> {
        Err(SamlVerificationError::Rejected(
            ResponseRejection::WrongInResponseTo,
        ))
    }
}

const VERIFIER_CLOCK: i64 = 1_796_000_007;

struct ExpectingVerifier {
    settings: MergedSettings,
    now: i64,
}

#[async_trait]
impl SamlResponseVerifier for ExpectingVerifier {
    async fn verify(
        &self,
        _request: &VerifyRequest<'_>,
        settings: &MergedSettings,
        now: i64,
    ) -> Result<VerifiedResponse, SamlVerificationError> {
        if *settings != self.settings || now != self.now {
            return Err(SamlVerificationError::Rejected(
                ResponseRejection::WrongInResponseTo,
            ));
        }
        Ok(VerifiedResponse {
            in_response_to: Some("REQ1".to_owned()),
            issuer: None,
            destination: None,
            assertions: Vec::new(),
            signed_response: true,
        })
    }
}

#[tokio::test]
async fn verify_response_passes_the_settings_and_the_clock() {
    let (mut provider, _cache, _fetcher) = super::inline_provider(super::IDP_XML);
    provider.clock = Arc::new(|| VERIFIER_CLOCK);
    let settings = provider
        .prepared_settings(&super::urls(), false)
        .await
        .unwrap();
    provider.verifier = Arc::new(ExpectingVerifier {
        settings: settings.clone(),
        now: VERIFIER_CLOCK,
    });
    let request = VerifyRequest {
        response_xml: b"<samlp:Response/>",
        expected_request_id: Some("REQ1"),
    };
    let verified = provider.verify_response(&request, &settings).await.unwrap();
    assert_eq!(verified.in_response_to.as_deref(), Some("REQ1"));
}
