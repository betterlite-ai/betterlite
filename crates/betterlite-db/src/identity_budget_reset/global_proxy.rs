use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_BUDGET_NAME;

use crate::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;

use super::phase::IdentityPhase;
use super::write_transactional::ResetWrite;

#[must_use]
pub(crate) fn accumulator_cache_keys(phase: IdentityPhase, writes: &[ResetWrite]) -> Vec<String> {
    let proxy_reset = phase == IdentityPhase::Users
        && writes
            .iter()
            .any(|write| write.identifier == LITELLM_PROXY_BUDGET_NAME);
    if proxy_reset {
        return vec![GLOBAL_PROXY_SPEND_CACHE_KEY.to_owned()];
    }
    Vec::new()
}

mod tests;
