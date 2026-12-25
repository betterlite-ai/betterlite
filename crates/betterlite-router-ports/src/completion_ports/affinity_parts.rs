use std::sync::{Mutex, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_router::responses_affinity::history::AffinityRequest;
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::RouterError;

// The request parts the encrypted content affinity check may rewrite, beside their state before the route lent them out.
pub(crate) struct AffinityParts {
    pub(crate) before: AffinityRequest,
    pub(crate) lent: Mutex<AffinityRequest>,
}

impl AffinityParts {
    // Only a router that registered the check reads the parts, so every other route parses nothing.
    pub(crate) fn lend(
        services: &dyn RouteServices,
        request: &RequestMap,
        messages: &Json,
    ) -> Option<Self> {
        services.responses_affinity()?;
        let before = AffinityRequest::from_request(request, Some(messages));
        Some(Self {
            lent: Mutex::new(before.clone()),
            before,
        })
    }

    // The request keys the filter rewrote, for the caller to write over its own request map.
    pub(crate) fn edits(self) -> Result<RequestMap, RouterError> {
        let after = self
            .lent
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(after.edits(&self.before)?)
    }

    // The keys the filter rewrote on the request alone: the messages argument it was lent is a list the caller never sends, so its strip stays out.
    pub(crate) fn request_edits(mut self) -> Result<RequestMap, RouterError> {
        let lent = self.lent.get_mut().unwrap_or_else(PoisonError::into_inner);
        lent.messages.clone_from(&self.before.messages);
        self.edits()
    }
}
