use betterlite_config::sections::jwt_settings::Settings;

use super::input::HandlerSettings;

pub(super) fn settings_for(input: &HandlerSettings) -> Settings {
    let mut settings = Settings::default();
    settings
        .claims
        .user_id_jwt_field
        .clone_from(&input.id_jwt_field);
    settings
        .claims
        .user_email_jwt_field
        .clone_from(&input.email_jwt_field);
    settings
        .claims
        .user_allowed_email_domain
        .clone_from(&input.allowed_email_domain);
    settings
}
