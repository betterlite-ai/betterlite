use betterlite_config::sections::jwt_settings::Settings;

use super::input::HandlerSettings;

pub(super) fn settings_for(input: &HandlerSettings) -> Settings {
    let mut settings = Settings::default();
    settings.claims.user_id_jwt_field = input.user_id_jwt_field.clone();
    settings.claims.user_email_jwt_field = input.user_email_jwt_field.clone();
    settings.claims.user_allowed_email_domain = input.user_allowed_email_domain.clone();
    settings
}
