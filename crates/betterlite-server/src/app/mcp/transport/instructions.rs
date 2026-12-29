use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_mcp::client::sessions::{client::SessionClient, run::run_with_session};
use betterlite_mcp::config_loader::ports::InstructionsCache;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::{
    check::ServerHealthChecks as _, instructions::ServerInstructions as _, ports::SessionError,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::ops_auth::initialize::merge_instructions;
use betterlite_server_mcp::mcp::upstream_auth::stdio::build_stdio_env;
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientRequest};

use crate::app::mcp::core::{
    McpCore,
    health::{McpHealth, SessionCheck},
};
use crate::app::mcp::upstream::McpUpstream;

// HealthService owns readiness and cooldowns. Its public API exposes no text,
// so retain the successful probe's reply for the gateway until the same reload.
pub(in crate::app::mcp) struct Instructions {
    health: Arc<McpHealth>,
    replies: Mutex<BTreeMap<String, String>>,
}

impl InstructionsCache for Instructions {
    fn clear(&self) {
        self.health.clear();
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

impl Instructions {
    pub(in crate::app::mcp) fn bind(
        core: &McpCore,
        upstream: Option<&Arc<McpUpstream>>,
    ) -> Arc<Self> {
        let instructions = Arc::new(Self {
            health: Arc::clone(&core.health),
            replies: Mutex::default(),
        });
        if let Err(error) = core
            .registry
            .instructions
            .cache
            .set(Arc::<Self>::clone(&instructions))
        {
            tracing::error!(%error, "MCP registry already has an instructions cache");
        }
        let target = upstream.map(Arc::downgrade);
        let view = Arc::downgrade(&instructions);
        let probe: Box<SessionCheck> = Box::new(move |server, _headers, _timeout| {
            let client = target.as_ref().and_then(Weak::upgrade);
            let active = view.upgrade();
            Box::pin(async move {
                let live = client.ok_or(SessionError::Cancelled)?;
                let cache = active.ok_or(SessionError::Cancelled)?;
                let reply = initialize(&live, server).await?;
                if let Some(text) = &reply {
                    let mut replies = cache.replies.lock().unwrap_or_else(PoisonError::into_inner);
                    replies.insert(server.fields.server_id.clone(), text.clone());
                }
                Ok(reply)
            })
        });
        if core.health_sources.sessions.set(probe).is_err() {
            tracing::error!("MCP health session already bound");
        }
        instructions
    }

    pub(super) async fn warm(&self, server: &MCPServer) {
        if !self.health.instructions_are_ready(server) {
            self.health.ensure_instructions_cached(server).await;
            return;
        }
        let fields = &server.fields;
        let id = &fields.server_id;
        // A tools/list can have populated HealthService before the first initialize.
        if self.health.last_probe_within_cooldown(id) || self.health.uses_reachability(server) {
            return;
        }
        if self.merge(slice::from_ref(server)).is_some() || fields.spec_path.is_some() {
            return;
        }
        self.health.record_instructions_probe(id);
        let _health = self.health.session_health(server).await;
    }

    pub(super) fn merge(&self, allowed: &[MCPServer]) -> Option<String> {
        merge_instructions(
            allowed,
            &self.replies.lock().unwrap_or_else(PoisonError::into_inner),
        )
    }
}

async fn initialize(
    upstream: &McpUpstream,
    server: &MCPServer,
) -> Result<Option<String>, SessionError> {
    let clients = &upstream.clients;
    let headers = clients
        .environment
        .static_headers(server, None, false)
        .await
        .map_err(|error| SessionError::Failed(error.to_string()))?;
    let mut request = ClientRequest {
        server,
        extra_headers: headers.unwrap_or_default(),
        mcp_auth_header: None,
        stdio_env: build_stdio_env(server, &[]),
        caller: Caller {
            auth: None,
            raw_headers: &[],
            client_ip: None,
            root_path: &clients.settings.scalar_root_path,
        },
        protocol_override: None,
        subject_token: None,
    };
    let prepared = clients
        .create_client(&mut request, &mut McpContext::default())
        .await
        .map_err(|error| SessionError::Failed(error.to_string()))?;
    let fetcher = &upstream.listing.fetcher;
    let mut session = SessionClient {
        runtime: Arc::clone(&fetcher.runtime),
        auth: prepared.auth,
        settings: prepared.settings,
        tracker: fetcher.tracker.clone(),
        caller_cancelled: fetcher.cancelled.clone(),
        last_initialize_instructions: None,
    };
    run_with_session(&mut session, async |_session| Ok(()), true)
        .await
        .map_err(|error| SessionError::Failed(error.to_string()))?;
    Ok(session.last_initialize_instructions)
}
