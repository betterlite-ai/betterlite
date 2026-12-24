use std::sync::Arc;

use betterlite_roi::settings::ROISettings;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use betterlite_server_spend::roi_github::client::GitHub;
use betterlite_server_spend::roi_github::error::SourceError;

pub type GitHubFactory<T> =
    Arc<dyn Fn(&ROISettings, Option<T>) -> Result<GitHub<T>, SourceError> + Send + Sync>;

pub type SyncClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub type UuidSource = Arc<dyn Fn() -> Uuid + Send + Sync>;
