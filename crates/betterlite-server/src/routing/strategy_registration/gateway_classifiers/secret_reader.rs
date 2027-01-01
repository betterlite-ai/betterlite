use std::sync::mpsc::sync_channel;

use betterlite_router::strategy_registration::complexity::gateway::{
    GatewayError, TypesafeSecrets,
};
use betterlite_router::strategy_registration::declarations::Marker;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::tier_definitions::checks::ClassifierKind;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::runtime::{Builder, RuntimeFlavor};
use tokio::task::block_in_place;
use tokio::time::{Instant, timeout_at};

use super::super::{LiveStrategies, Phase, SECRET_WAIT};

const KEY: &str = "TYPESAFE_API_KEY";
const BASE: &str = "TYPESAFE_API_BASE";

impl LiveStrategies {
    pub(in crate::routing::strategy_registration) fn prefetch(
        &self,
        marker: &mut Marker,
        phase: Phase,
    ) -> Result<(), RegistrationError> {
        let Marker::Complexity(declared) = marker else {
            return Ok(());
        };
        let Some(config) = &declared.jev else {
            return Ok(());
        };
        if config.deployment_name.is_some() || config.api_base.is_some() {
            return Ok(());
        }
        let read_key = config.api_key.is_none();
        let deadline = Instant::now()
            .checked_add(SECRET_WAIT)
            .unwrap_or_else(Instant::now);
        let resolve = || {
            self.runtime
                .block_on(snapshot(&self.secrets, read_key, deadline))
        };
        let prepared = match phase {
            Phase::Startup => resolve(),
            Phase::Edit if self.runtime.runtime_flavor() == RuntimeFlavor::CurrentThread => {
                self.synchronous_edit(read_key, deadline)
            }
            Phase::Edit => block_in_place(resolve),
        };
        declared.typesafe = prepared.map_err(|source| RegistrationError::Gateway {
            kind: ClassifierKind::Jev,
            source,
        })?;
        Ok(())
    }

    // The database port still requires an immediate Result on a current-thread runtime, even for rollback.
    fn synchronous_edit(
        &self,
        read_key: bool,
        deadline: Instant,
    ) -> Result<TypesafeSecrets, GatewayError> {
        let first = if read_key { KEY } else { BASE };
        let secrets = self.secrets.clone();
        let (sender, receiver) = sync_channel(1);
        let reading = self.tasks.spawn_blocking_on(
            move || {
                let result = Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|source| GatewayError::SecretRuntime {
                        name: first,
                        source,
                    })
                    .and_then(|own| own.block_on(snapshot(&secrets, read_key, deadline)));
                let _answered = sender.send(result);
            },
            &self.runtime,
        );
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|source| {
                reading.abort();
                GatewayError::SecretReceive {
                    name: first,
                    source,
                }
            })?
    }
}

pub(crate) async fn snapshot(
    secrets: &LiveSecrets,
    read_key: bool,
    deadline: Instant,
) -> Result<TypesafeSecrets, GatewayError> {
    let mut values = TypesafeSecrets::default();
    if read_key {
        values.api_key = read(secrets, KEY, deadline).await?;
        if values.api_key.is_none() {
            return Ok(values);
        }
    }
    values.api_base = read(secrets, BASE, deadline).await?;
    Ok(values)
}

async fn read(
    secrets: &LiveSecrets,
    name: &'static str,
    deadline: Instant,
) -> Result<Option<SecretString>, GatewayError> {
    if Instant::now() >= deadline {
        return Err(GatewayError::SecretExpired { name });
    }
    timeout_at(deadline, secrets.secret_str(name))
        .await
        .map_err(|source| GatewayError::SecretWait { name, source })?
        .map_err(|source| GatewayError::Secret { name, source })
}
