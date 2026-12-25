use crate::api::anthropic_beta_filter::Headers;
use crate::json_messages_policy::MessagesCredentials;

use super::{MessagesHostCall, MessagesHostPrepared};

// the JSON subclass resolves the caller's key and base, then the descriptor's env vars, then litellm.api_key
pub(super) const fn credentials<'call>(
    call: &MessagesHostCall<'call>,
    api_base: Option<&'call str>,
) -> MessagesCredentials<'call> {
    MessagesCredentials {
        api_base,
        api_key: call.api_key,
        global_api_key: call.sources.hosts.global_api_key.as_ref(),
        lookup: call.sources.lookup,
    }
}

// every pass-through class hands the caller's base on, so the URL step resolves it
pub(super) fn passed_base(call: &MessagesHostCall<'_>, headers: Headers) -> MessagesHostPrepared {
    MessagesHostPrepared {
        headers,
        api_base: call.api_base.map(str::to_owned),
    }
}
