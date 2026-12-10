use crate::loader::EnvironmentLookup;

mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub email: String,
    pub display_name: String,
    pub user_id: String,
    pub first_name: String,
    pub last_name: String,
}

#[must_use]
pub fn load_microsoft_settings<L>(lookup: &L) -> Settings
where
    L: EnvironmentLookup,
{
    let [email, display_name, user_id, first_name, last_name] = [
        ("EMAIL", "userPrincipalName"),
        ("DISPLAY_NAME", "displayName"),
        ("ID", "id"),
        ("FIRST_NAME", "givenName"),
        ("LAST_NAME", "surname"),
    ]
    .map(|(name, default)| {
        lookup
            .lookup(&format!("MICROSOFT_USER_{name}_ATTRIBUTE"))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_owned())
    });
    Settings {
        email,
        display_name,
        user_id,
        first_name,
        last_name,
    }
}
