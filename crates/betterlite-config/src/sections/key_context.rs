mod tests;

use crate::sections::auth_end_users;

// B739 parses litellm_settings.max_end_user_budget_id; this section reads the same shared setting, one owner.
pub type Raw = auth_end_users::Raw;
pub type Settings = auth_end_users::Settings;
