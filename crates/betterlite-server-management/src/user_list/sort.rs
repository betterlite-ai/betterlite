use super::error::UserListError;

pub fn order_sql(requested: Option<&str>, direction: &str) -> Result<String, UserListError> {
    let Some(column) = requested else {
        return Ok(String::from("\"created_at\" DESC"));
    };
    if !matches!(
        column,
        "user_id" | "user_email" | "created_at" | "spend" | "user_alias" | "user_role"
    ) {
        return Err(UserListError::SortColumn);
    }
    let order = match direction.to_lowercase().as_str() {
        "asc" => "ASC",
        "desc" => "DESC",
        _ => return Err(UserListError::SortOrder),
    };
    Ok(format!("\"{column}\" {order}"))
}
