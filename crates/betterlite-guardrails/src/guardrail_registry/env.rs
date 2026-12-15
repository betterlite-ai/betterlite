use std::borrow::Cow;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use secrecy::{ExposeSecret as _, SecretString};

const MISSING_ENV: &str = "None";
const ENVIRONMENT_PREFIX: &str = "os.environ/";

pub(super) fn resolve_env(params: &mut LitellmParams, env: &dyn EnvironmentLookup) {
    let fields = &mut params.base.fields;
    if let Some(current) = fields.api_key.as_ref().map(|key| key.expose_secret())
        && let Cow::Owned(secret) = resolved_value(current, env)
    {
        fields.api_key = Some(SecretString::from(secret));
    }
    if let Some(current) = fields.api_base.clone()
        && let Cow::Owned(base) = resolved_value(&current, env)
    {
        fields.api_base = Some(base);
    }
}

fn resolved_value<'reference>(
    value: &'reference str,
    env: &dyn EnvironmentLookup,
) -> Cow<'reference, str> {
    let Some(name) = value.strip_prefix(ENVIRONMENT_PREFIX) else {
        return Cow::Borrowed(value);
    };
    let resolved = env.lookup(name).unwrap_or_else(|| MISSING_ENV.to_owned());
    Cow::Owned(resolved)
}
