use betterlite_models::identity::provider_id::ProviderId;

pub const COMPATIBLE_SLUGS: &[&str] = &[];

#[must_use]
pub fn from_slug(slug: &str) -> Option<ProviderId> {
    COMPATIBLE_SLUGS
        .iter()
        .find(|candidate| **candidate == slug)
        .and_then(|candidate| candidate.parse().ok())
}
