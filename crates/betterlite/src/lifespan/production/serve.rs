use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server::server;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use crate::job_scheduler::BoxFuture;
use crate::lifespan::error::ServeError;
use crate::lifespan::ports::{ProxyServe, RealProxyServe, ServeAddress};

impl ProxyServe for RealProxyServe {
    #[cfg_attr(test, mutants::skip)]
    fn run<'serve>(
        &'serve self,
        config: Config,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
        python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        Box::pin(async move {
            let random = StdRng::try_from_rng(&mut SysRng).map_err(|_error| ServeError::Random)?;
            let chat = chat_executor(&config, environment, random)?;
            server::run(config, chat, address.host, address.port, python_hooks).await?;
            Ok(())
        })
    }
}
