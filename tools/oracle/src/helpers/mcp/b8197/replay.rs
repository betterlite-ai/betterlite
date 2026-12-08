use super::Fixture;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::mcp_client_resources::types::{Prompt, Resource, ResourceTemplate};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::names::add_server_prefix_to_name;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, get_server_prefix};
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_auth::PreparedHeaders;
use betterlite_server_mcp::mcp::ops_listing::Request;
use betterlite_server_mcp::mcp::ops_listing::backend::{
    Backend, DiscoveryItems, DiscoveryKind, ServerCall,
};
use betterlite_server_mcp::mcp::ops_listing::credentials::{CredentialError, Credentials};
use betterlite_server_mcp::mcp::ops_listing::scope::Scope;
use betterlite_server_mcp::mcp::ops_scoping::denial::Denial;
use betterlite_server_mcp::mcp::tool_listing::error::{Failure, ListingError, map_failure};
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io::{Error, ErrorKind};

pub(super) struct Replay<'input>(pub &'input [Fixture]);
impl Backend for Replay<'_> {
    fn tools(
        &self,
        call: ServerCall<'_, '_>,
        _context: &mut McpContext,
    ) -> impl Future<Output = Result<Vec<MCPTool>, ListingError>> + Send {
        let fixture = self
            .0
            .iter()
            .find(|item| item.server.fields.server_id == call.server.fields.server_id);
        let Some(row) = fixture.filter(|item| !item.fail) else {
            return ready(Err(map_failure(
                Failure::Connection(Error::new(ErrorKind::ConnectionRefused, "fixture")),
                &call.server.fields.name,
                false,
            )));
        };
        let prefix = get_server_prefix(call.server, &PrefixPolicy::default());
        ready(Ok(row
            .names
            .iter()
            .map(|name| MCPTool {
                name: add_server_prefix_to_name(name, &prefix, "-"),
                description: None,
                title: None,
                input_schema: BTreeMap::new(),
                output_schema: None,
                execution: None,
                annotations: None,
                icons: None,
                meta: None,
            })
            .collect()))
    }
    fn discover(
        &self,
        kind: DiscoveryKind,
        call: ServerCall<'_, '_>,
    ) -> impl Future<Output = DiscoveryItems> + Send {
        let mut items = DiscoveryItems::default();
        let fixture = self
            .0
            .iter()
            .find(|item| item.server.fields.server_id == call.server.fields.server_id);
        if let Some(row) = fixture.filter(|item| !item.fail) {
            let prefix = get_server_prefix(call.server, &PrefixPolicy::default());
            for bare in &row.names {
                let name = add_server_prefix_to_name(bare, &prefix, "-");
                match kind {
                    DiscoveryKind::Prompts => items.prompts.push(Prompt {
                        name,
                        description: None,
                        arguments: None,
                        extra: serde_json::Map::new(),
                    }),
                    DiscoveryKind::Resources => items.resources.push(Resource {
                        name,
                        uri: "file:///item".to_owned(),
                        description: None,
                        mime_type: None,
                        extra: serde_json::Map::new(),
                    }),
                    DiscoveryKind::Templates => items.templates.push(ResourceTemplate {
                        name,
                        uri_template: "file:///{item}".to_owned(),
                        description: None,
                        mime_type: None,
                        extra: serde_json::Map::new(),
                    }),
                }
            }
        }
        ready(items)
    }
    fn exposes(&self, _server: &MCPServer, _name: &str) -> bool {
        false
    }
}
impl Scope for Replay<'_> {
    type Error = Error;
    fn servers(
        &self,
        _request: &Request<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, Denial>> + Send {
        ready(Ok(self.0.iter().map(|item| item.server.clone()).collect()))
    }
    fn tools(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<Option<Vec<String>>, Error>> + Send {
        ready(Ok(None))
    }
}
impl Credentials for Replay<'_> {
    type Prefetched = ();
    async fn prefetch(&self, _servers: &[MCPServer], _auth: Option<&UserAPIKeyAuth>) {}
    fn resolve(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
        _prefetched: &(),
        _headers: &mut PreparedHeaders,
    ) -> impl Future<Output = Result<(), CredentialError>> + Send {
        ready(Ok(()))
    }
}
