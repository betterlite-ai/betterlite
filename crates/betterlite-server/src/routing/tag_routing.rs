use betterlite_config::sections::tag_routing as config;
use betterlite_router::tag_routing::service::TagPolicy;

mod tests;

#[must_use]
pub fn resolve(section: &config::Settings) -> TagPolicy {
    TagPolicy {
        enable_tag_filtering: section.enable_tag_filtering,
        match_any: section.tag_filtering_match_any,
        routing_prefix: section.tag_routing_prefix.clone().unwrap_or_default(),
    }
}
