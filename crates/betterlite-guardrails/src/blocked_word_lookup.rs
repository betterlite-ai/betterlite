use betterlite_config::sections::content_filter_records::ContentFilterAction;
use indexmap::IndexMap;

mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockedWordMatch<'words> {
    pub keyword: &'words str,
    pub action: ContentFilterAction,
    pub description: Option<&'words str>,
}

// a literal substring test in table order, unlike the all-word regex loop that filters requests
#[must_use]
pub fn check_blocked_words<'words>(
    blocked_words: &'words IndexMap<String, (ContentFilterAction, Option<String>)>,
    text: &str,
) -> Option<BlockedWordMatch<'words>> {
    let text_lower = text.to_lowercase();
    let (keyword, (action, description)) = blocked_words
        .iter()
        .find(|(candidate, _)| text_lower.contains(candidate.as_str()))?;
    tracing::debug!("Blocked word '{keyword}' found with action {action:?}");
    Some(BlockedWordMatch {
        keyword: keyword.as_str(),
        action: *action,
        description: description.as_deref(),
    })
}
