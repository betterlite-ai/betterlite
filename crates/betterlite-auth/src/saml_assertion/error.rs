use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SamlAssertionError {
    #[error("SAML response exceeds the maximum allowed size.")]
    TooLarge,
    #[error("the SAMLResponse is not valid base64")]
    Base64,
    #[error("SAML response references an unknown or already-used login request.")]
    UnknownRequest,
    #[error("SAML response is not bound to this browser's login request.")]
    NotBound,
    #[error("Unsolicited (IdP-initiated) SAML responses are disabled.")]
    UnsolicitedDisabled,
    #[error(
        "Unsolicited (IdP-initiated) SAML responses require a shared Redis cache so the replay guard is enforced across every worker."
    )]
    UnsolicitedWithoutRedis,
    #[error("SAML assertion is missing the required ID attribute.")]
    MissingAssertionId,
    #[error("SAML assertion has already been used (replay detected).")]
    Replayed,
    #[error(
        "SAML assertion did not contain an email address, but ALLOWED_EMAIL_DOMAINS restricts sign-in by email domain."
    )]
    MissingEmail,
    #[error("SAML assertion did not contain a usable subject (NameID) or email.")]
    MissingSubject,
}
