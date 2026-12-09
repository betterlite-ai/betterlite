use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use uuid::Uuid;

pub const USER_ID_FIELD: &str = "user_id";
pub const AUTO_CREATE_KEY_FIELD: &str = "auto_create_key";
pub const TABLE_NAME_FIELD: &str = "table_name";
pub const USER_TABLE: &str = "user";
pub const TEAMS_FIELD: &str = "teams";

// _update_internal_new_user_params: an existing null user_id is generated, auto_create_key is consumed,
// the configured defaults apply to every non-proxy-admin role, and teams are removed last.
pub fn update_internal_new_user_params(
    settings: &Settings,
    defaults: Option<&DefaultUserParams>,
    data: &mut BTreeMap<String, JsonData>,
    user_role: Option<UserRole>,
) {
    if matches!(data.get(USER_ID_FIELD), Some(JsonData::Null)) {
        data.insert(
            USER_ID_FIELD.to_owned(),
            JsonData::String(Uuid::new_v4().to_string()),
        );
    }
    let auto_create_key = data.remove(AUTO_CREATE_KEY_FIELD);
    if matches!(auto_create_key, Some(JsonData::Bool(false))) {
        data.insert(
            TABLE_NAME_FIELD.to_owned(),
            JsonData::String(USER_TABLE.to_owned()),
        );
    }
    let role = user_role.map(|role| role.to_string());
    settings.apply_new_user_defaults(data, role.as_deref(), defaults);
    data.remove(TEAMS_FIELD);
}
