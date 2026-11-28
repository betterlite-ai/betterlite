use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ResponseRejection {
    #[error("the SAML response declares a version other than 2.0")]
    UnsupportedVersion,
    #[error("the SAML response has no ID attribute")]
    MissingId,
    #[error("the SAML response has no single Status element")]
    MissingStatus,
    #[error("the SAML Status has no single StatusCode")]
    MissingStatusCode,
    #[error("the SAML response status is not Success")]
    UnsuccessfulStatus,
    #[error("the SAML response must hold exactly one assertion")]
    WrongNumberOfAssertions,
    #[error("the SAML response holds an encrypted assertion or an encrypted NameID")]
    EncryptedElement,
    #[error("a signature covers an element that is neither the response nor its assertion")]
    WrongSignedElement,
    #[error("a signed element has no ID")]
    SignedElementWithoutId,
    #[error("two signed elements share an ID")]
    DuplicatedSignedElement,
    #[error("a signature does not reference its own signed element")]
    InvalidSignedReference,
    #[error("the signatures cover an unexpected set of elements")]
    UnexpectedSignedElements,
    #[error("the response carries more than one signature")]
    WrongNumberOfResponseSignatures,
    #[error("the assertion carries more than one signature")]
    WrongNumberOfAssertionSignatures,
    #[error("a signature uses a deprecated algorithm")]
    DeprecatedAlgorithm,
    #[error("the response answers another login request")]
    WrongInResponseTo,
    #[error("the assertion holds no single Conditions element")]
    WrongNumberOfConditions,
    #[error("the assertion is not yet valid")]
    AssertionNotYetValid,
    #[error("the assertion has expired")]
    AssertionExpired,
    #[error("the assertion holds no single AuthnStatement")]
    WrongNumberOfAuthnStatements,
    #[error("the assertion holds no AttributeStatement")]
    MissingAttributeStatement,
    #[error("the assertion holds an encrypted attribute")]
    EncryptedAttribute,
    #[error("the response has an empty Destination")]
    EmptyDestination,
    #[error("the response was received at another destination")]
    WrongDestination,
    #[error("the response addresses another audience")]
    WrongAudience,
    #[error("the response Issuer is repeated")]
    IssuerRepeated,
    #[error("the assertion Issuer is missing or repeated")]
    AssertionIssuerMissing,
    #[error("an Issuer is not the IdP entity id")]
    WrongIssuer,
    #[error("the assertion session has expired")]
    SessionExpired,
    #[error("the response holds no valid SubjectConfirmation")]
    NoSubjectConfirmation,
    #[error("the assertion is not signed")]
    AssertionNotSigned,
    #[error("the response is not signed")]
    ResponseNotSigned,
    #[error("no signature covers the response or its assertion")]
    NoSignature,
    #[error("the assertion holds no NameID")]
    MissingNameId,
    #[error("the NameID value is empty")]
    EmptyNameId,
    #[error("the NameID SPNameQualifier is not the SP entity id")]
    SpNameQualifierMismatch,
    #[error("the assertion repeats an attribute Name")]
    DuplicatedAttributeName,
    #[error("a SAML timestamp cannot be read")]
    InvalidTimestamp,
    #[error("no IdP signing certificate is configured")]
    NoSigningCertificate,
    #[error("an IdP signing certificate is not a certificate")]
    InvalidCertificate,
    #[error("the ACS URL has no scheme")]
    InvalidAcsUrl,
    #[error("the response holds no assertion directly under it")]
    AssertionNotOnResponse,
    #[error("the verified response holds no matching assertion")]
    AssertionNotVerified,
}

mod tests;
