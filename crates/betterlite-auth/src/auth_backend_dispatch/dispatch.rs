use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::errors;
use super::mapping;
use super::ports::{MappingOutcome, Ports, RequestContext, VERIFICATION_MISSING};
use super::settings::DispatchSettings;
use super::standard;

// The dispatch runs once the selection picked the JWT validator; the token has not been verified yet.
pub struct JwtDispatch<'request> {
    pub token: SecretString,
    pub request: RequestContext<'request>,
    pub database: bool,
}

pub enum Outcome {
    Authenticated(Box<UserAPIKeyAuth>),
}

// backend_dispatch's JWT half: the mapped-key flow first, then the standard builder and its budget sequence.
pub async fn dispatch_jwt(
    jwt: JwtDispatch<'_>,
    ports: &Ports,
    settings: &DispatchSettings,
) -> Result<Outcome, Box<AuthFailure>> {
    if settings.mapping_configured {
        let Some(verification) = ports.verification.as_deref() else {
            return Err(errors::missing(VERIFICATION_MISSING));
        };
        let claims = verification.verify(&jwt.token).await?;
        match mapping::resolve(&claims, ports).await? {
            MappingOutcome::Mapped(token) => {
                let mapped = mapping::apply(*token, &claims);
                let backfilled =
                    mapping::backfill_email(mapped, &claims, ports.users.as_deref()).await;
                return Ok(Outcome::Authenticated(Box::new(backfilled)));
            }
            MappingOutcome::Pending(pending) => {
                let token = standard::authorize(jwt, Some(&pending), ports, settings).await?;
                return Ok(Outcome::Authenticated(Box::new(token)));
            }
            MappingOutcome::NoMapping => {}
        }
    }
    let token = standard::authorize(jwt, None, ports, settings).await?;
    Ok(Outcome::Authenticated(Box::new(token)))
}
