use betterlite_db::budget_permission_rows::JsonData;

use crate::user_fields::password::PASSWORD_FIELD;

pub const DATA_FIELD: &str = "data";

// _strip_password_from_response: only the response object and one object nested under data lose the field; deeper nesting and non-objects stay untouched.
pub fn strip_password_from_response(response: &mut JsonData) {
    let JsonData::Object(fields) = response else {
        return;
    };
    fields.remove(PASSWORD_FIELD);
    let Some(JsonData::Object(nested)) = fields.get_mut(DATA_FIELD) else {
        return;
    };
    nested.remove(PASSWORD_FIELD);
}
