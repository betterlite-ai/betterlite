#![cfg(test)]

use std::sync::Arc;

use betterlite_models::identity::provider_id::ProviderId;
use rstest::rstest;

use crate::azure_dispatch::call::Composition;
use crate::operation::OperationError;
use crate::provider::{Adapter as _, Provider};

use super::HostedPlatform;

fn composition() -> Arc<Composition> {
    Arc::new(Composition::default())
}

// Every slug get_llm_provider knows for a hosted platform resolves to its own member of the one adapter.
#[rstest]
#[case::fireworks_ai("fireworks_ai", HostedPlatform::FireworksAi)]
#[case::together_ai("together_ai", HostedPlatform::TogetherAi)]
#[case::groq("groq", HostedPlatform::Groq)]
#[case::cloudflare("cloudflare", HostedPlatform::Cloudflare)]
#[case::perplexity("perplexity", HostedPlatform::Perplexity)]
#[case::nvidia_nim("nvidia_nim", HostedPlatform::NvidiaNim)]
fn hosted_slugs(#[case] slug: &str, #[case] platform: HostedPlatform) {
    let provider = Provider::from_slug(slug, &composition()).expect("a hosted platform slug");
    assert_eq!(provider, Provider::HostedPlatform(platform));
    assert_eq!(platform.endpoint().slug, slug);
    assert_eq!(HostedPlatform::NAME, "hosted_platform");
}

// A lookalike slug is not one of the six, so it keeps its own 501 rather than reaching a hosted host.
#[rstest]
#[case::fireworks("fireworks")]
#[case::togetherai("togetherai")]
#[case::nvidia("nvidia")]
#[case::groq_case("GROQ")]
fn foreign_slugs(#[case] slug: &str) {
    let error = Provider::from_slug(slug, &composition()).expect_err("no hosted platform");
    let OperationError::UnavailableAdapter { provider } = error else {
        panic!("an unknown slug answers UnavailableAdapter");
    };
    assert_eq!(provider, slug);
    assert!(
        slug.parse::<ProviderId>().is_err(),
        "{slug} is not a provider id"
    );
}
