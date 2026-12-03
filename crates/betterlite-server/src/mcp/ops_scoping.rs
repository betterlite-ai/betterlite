pub mod ancillary;
pub mod denial;
pub mod resolution;
mod tests;
pub mod tools;

use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, iter_known_server_prefixes};
use indexmap::IndexMap;
use std::error::Error;
use std::future::Future;

#[must_use]
pub fn server_answers_to(server: &MCPServer, name: &str, policy: &PrefixPolicy) -> bool {
    let requested = name.to_lowercase();
    iter_known_server_prefixes(server, policy)
        .iter()
        .any(|known| known.to_lowercase() == requested)
}

pub async fn filter_servers<Lookup, Pending, Failure>(
    requested: Option<&[String]>,
    allowed: Vec<MCPServer>,
    policy: &PrefixPolicy,
    groups: Lookup,
) -> Vec<MCPServer>
where
    Lookup: Fn(String) -> Pending,
    Pending: Future<Output = Result<Vec<String>, Failure>>,
    Failure: Error,
{
    let Some(names) = requested else {
        return allowed;
    };
    let mut selected = IndexMap::new();
    for name in names {
        if let Some(server) = allowed
            .iter()
            .find(|server| server_answers_to(server, name, policy))
        {
            selected.insert(server.fields.server_id.clone(), server.clone());
            continue;
        }
        match groups(name.clone()).await {
            Ok(ids) => {
                for id in ids {
                    for server in allowed
                        .iter()
                        .filter(|server| server.fields.server_id == id)
                    {
                        selected.insert(id.clone(), server.clone());
                    }
                }
            }
            Err(error) => tracing::debug!(%error, "MCP scope group lookup failed"),
        }
    }
    selected.into_values().collect()
}
