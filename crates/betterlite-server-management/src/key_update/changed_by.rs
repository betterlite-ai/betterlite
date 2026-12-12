use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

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
