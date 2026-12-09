use crate::mcp::catalog_guard::CatalogAlert;
use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;
use std::sync::{Mutex, PoisonError};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum AlertType {
    PinnedToolsChanged,
    ToolDescriptionBlocked,
}

impl AlertType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PinnedToolsChanged => "mcp_pinned_tools_changed",
            Self::ToolDescriptionBlocked => "mcp_tool_description_blocked",
        }
    }
}

pub struct AlertRequest<'alert> {
    pub message: &'alert str,
    pub level: &'static str,
    pub alert_type: AlertType,
    pub metadata: BTreeMap<String, String>,
}

pub trait AlertSender: Sync {
    type Error: Error + Send + Sync;
    fn send(
        &self,
        request: AlertRequest<'_>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

#[derive(Default)]
pub struct CatalogAlerts {
    signatures: Mutex<BTreeMap<(String, AlertType), String>>,
}

impl CatalogAlerts {
    pub async fn report<S>(
        &self,
        server: (&str, &str),
        alert_type: AlertType,
        alert: Option<&CatalogAlert>,
        sender: &S,
    ) where
        S: AlertSender,
    {
        let key = (server.0.to_owned(), alert_type);
        let Some(value) = alert else {
            self.forget(&key, None);
            return;
        };
        {
            let mut signatures = self
                .signatures
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if signatures.get(&key) == Some(&value.signature) {
                return;
            }
            signatures.insert(key.clone(), value.signature.clone())
        };
        tracing::warn!("{}", value.message);
        let request = AlertRequest {
            message: &value.message,
            level: "Medium",
            alert_type,
            metadata: BTreeMap::new(),
        };
        if let Err(error) = sender.send(request).await {
            tracing::warn!(
                "Failed to send {} alert for MCP server {}: {error}",
                alert_type.as_str(),
                server.1
            );
            self.forget(&key, Some(&value.signature));
        }
    }

    pub fn forget(&self, key: &(String, AlertType), signature: Option<&str>) {
        let mut signatures = self
            .signatures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if signature.is_none_or(|value| signatures.get(key).is_some_and(|stored| stored == value)) {
            signatures.remove(key);
        }
    }
}
