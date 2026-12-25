use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};

use betterlite_server_management::management_display_names::{DisplayNameError, DisplayNameStore};

use super::input::Database;

// The display-name batches B1645 runs, answered from the call's own rows
#[derive(Default)]
pub(super) struct FakeNameStore {
    pub(super) mcp: BTreeMap<String, String>,
    pub(super) agents: BTreeMap<String, String>,
    pub(super) keys: BTreeMap<String, String>,
}

// Every batch answers from its own map; only the category differs
macro_rules! name_batch {
    ($method:ident, $field:ident) => {
        fn $method(
            &self,
            ids: BTreeSet<String>,
        ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send {
            ready(Ok(ids
                .iter()
                .filter_map(|id| self.$field.get(id).map(|name| (id.clone(), name.clone())))
                .collect()))
        }
    };
}

impl DisplayNameStore for FakeNameStore {
    name_batch!(mcp_server_names, mcp);
    name_batch!(agent_names, agents);
    name_batch!(key_names, keys);
}

// LiteLLM's row rules: an MCP alias falls back to its server name, an empty key alias names nothing
pub(super) fn name_store(rows: Option<&Database>) -> FakeNameStore {
    let mut names = FakeNameStore::default();
    let Some(given) = rows else {
        return names;
    };
    for row in &given.mcp_servers {
        let alias = row.alias.as_deref().filter(|text| !text.is_empty());
        let server_name = row.server_name.as_deref().filter(|text| !text.is_empty());
        let label = alias.or(server_name);
        if let Some(text) = label {
            names.mcp.insert(row.server_id.clone(), text.to_owned());
        }
    }
    for row in &given.agents {
        names
            .agents
            .insert(row.agent_id.clone(), row.agent_name.clone());
    }
    for row in &given.keys {
        let Some(alias) = row.key_alias.as_deref() else {
            continue;
        };
        if !alias.is_empty() {
            names.keys.insert(row.token.clone(), alias.to_owned());
        }
    }
    names
}
