use crate::access::ToolsetScope;
use std::collections::BTreeSet;
mod tests;

pub(super) fn narrow(
    tools: Option<Vec<String>>,
    scope: Option<ToolsetScope>,
    server_id: &str,
) -> Option<Vec<String>> {
    let Some(grants) = scope else {
        return tools;
    };
    let scoped: BTreeSet<_> = grants
        .get(server_id)
        .into_iter()
        .flatten()
        .filter(|name| tools.as_ref().is_none_or(|allowed| allowed.contains(name)))
        .cloned()
        .collect();
    Some(scoped.into_iter().collect())
}
