use std::sync::Arc;

use betterlite_auth::auth_identity::roles::Role;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_prompts::registry::prompt_endpoint_contracts::table::PromptTableActions;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use tokio::sync::{Mutex, RwLock};

use super::error::PromptWriteError;
use crate::app::admin::prompts::PromptRouters;
use crate::auth::auth_identity::AuthContext;
use crate::routes::prompts::{read, write};

// Keep the handler state types inside the private routes::prompts module.
impl PromptRouters {
    pub(crate) fn from_registry<Table>(
        registry: Arc<RwLock<InMemoryPromptRegistry>>,
        table: Option<Table>,
        callbacks: Arc<Mutex<dyn PromptCallbackManager + Send>>,
    ) -> Self
    where
        Table: PromptTableActions + Clone + 'static,
    {
        let reader = read::PromptReadState {
            prompts: Arc::clone(&registry),
            table: table.clone().map(Arc::new),
        };
        let writer = PromptWriteState {
            table,
            registry,
            callbacks,
        };
        Self {
            read: read::routes(reader),
            write: write::routes(Arc::new(writer)),
        }
    }
}

pub(crate) struct PromptWriteState<Table> {
    pub(crate) table: Option<Table>,
    pub(crate) registry: Arc<RwLock<InMemoryPromptRegistry>>,
    pub(crate) callbacks: Arc<Mutex<dyn PromptCallbackManager + Send>>,
}

pub(super) struct Writer<'state, Table> {
    pub(super) table: &'state Table,
    pub(super) user_id: Option<String>,
}

impl<Table> PromptWriteState<Table>
where
    Table: PromptTableActions,
{
    pub(super) fn require_admin_and_db(
        &self,
        context: &AuthContext,
        action: &'static str,
    ) -> Result<Writer<'_, Table>, PromptWriteError<Table::Failure>> {
        let principal = &context.principal;
        if !principal.roles.contains(&Role::PlatformAdmin) {
            return Err(PromptWriteError::Forbidden { action });
        }
        let table = self
            .table
            .as_ref()
            .ok_or(PromptWriteError::<Table::Failure>::DbNotConnected)?;
        let user_id = principal.user.as_ref().map(|user| user.id.clone());
        Ok(Writer { table, user_id })
    }
}
