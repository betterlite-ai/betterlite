use std::str::from_utf8;

use async_trait::async_trait;
use samael::crypto::{CertificateDer, Crypto, CryptoProvider as _, ReduceMode};
use tokio::runtime::Handle;

use crate::saml_provider::settings::MergedSettings;
use crate::saml_provider::verify::{
    SamlResponseVerifier, SamlVerificationError, VerifiedResponse, VerifyRequest,
};

use super::certificates::signing_certificates;
use super::checks;
use super::document;
use super::projection;

pub struct XmlSignatureVerifier;

#[async_trait]
impl SamlResponseVerifier for XmlSignatureVerifier {
    async fn verify(
        &self,
        request: &VerifyRequest<'_>,
        settings: &MergedSettings,
        now: i64,
    ) -> Result<VerifiedResponse, SamlVerificationError> {
        let original = document::parse(request.response_xml)?;
        let checked = checks::check(&original, settings, request.expected_request_id, now)?;
        let certificates = signing_certificates(settings)?;
        let xml = from_utf8(request.response_xml)?;
        let reduced = reduce_signed_xml(xml.to_owned(), certificates).await?;
        let verified = document::parse_assertion(reduced.as_bytes())?;
        projection::verified_response(
            &original,
            verified.as_ref(),
            settings,
            checked.coverage,
            checked.not_on_or_after,
        )
        .map_err(SamlVerificationError::from)
    }
}

// xmlsec canonicalizes and hashes on the calling thread, so the work goes to the blocking pool and is awaited in place
async fn reduce_signed_xml(
    xml: String,
    certificates: Vec<Vec<u8>>,
) -> Result<String, SamlVerificationError> {
    let work = Handle::current().spawn_blocking(move || {
        let der_certificates: Vec<CertificateDer> =
            certificates.into_iter().map(CertificateDer::from).collect();
        Crypto::reduce_xml_to_signed(
            &xml,
            &der_certificates,
            ReduceMode::ValidateAndMarkNoAncestors,
        )
    });
    match work.await {
        Ok(result) => result.map_err(SamlVerificationError::Signature),
        Err(error) => Err(SamlVerificationError::Join(error)),
    }
}

mod tests;
