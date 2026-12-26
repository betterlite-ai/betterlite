use betterlite_models::decisions::Json;

use super::types::Deployment;
use crate::call_setup::RequestMap;

// A pick and the request keys the route assigned or popped while it picked, which Python's filters and the pre-routing pass make in place on request_kwargs.
pub struct Picked {
    pub deployment: Deployment,
    pub edits: RequestMap,
    pub removed: Vec<String>,
}

impl Picked {
    // Completion callers lend the request's own messages list; the others lend a made-up turn or the embedding input, with no thinking block to strip.
    pub fn apply(self, request: &mut RequestMap, messages: &mut Json) -> Deployment {
        if let Some(edited) = self.edits.get("messages") {
            messages.clone_from(edited);
        }
        request.retain(|key, _value| !self.removed.contains(key));
        request.extend(self.edits);
        self.deployment
    }
}
