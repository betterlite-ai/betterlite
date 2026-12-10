use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

// The two changed-by values update_key_fn computes: the soft-budget write names the caller or the proxy admin,
// while async_key_updated_hook receives the litellm-changed-by header exactly as the caller sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangedBy<'value> {
    pub write: &'value str,
    pub event: Option<&'value str>,
}

#[must_use]
pub fn changed_by<'value>(
    user_id: Option<&'value str>,
    header: Option<&'value str>,
) -> ChangedBy<'value> {
    ChangedBy {
        write: user_id.unwrap_or(LITELLM_PROXY_ADMIN_NAME),
        event: header,
    }
}
