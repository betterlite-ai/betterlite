#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStep {
    RemoveModelInfoJob,
    PauseScheduledJobs,
    StartShutdown,
    WaitForDrain,
    StopAudit,
    StopTokenRefresh,
    StopHealthWatchdog,
    StopViewSetup,
    DrainSpendProducer,
    StopInFlightJobs,
    FlushSpendCounters,
    DrainSpendLogs,
    StopConfigSync,
    StopAuthInvalidation,
    JoinConfigWorkers,
    DeregisterHeartbeat,
    FlushGatewayRequests,
    DisconnectDatabase,
    DrainPostCallRedisBatches,
    DisconnectResponseCache,
    CloseJwtHandler,
    CloseWriterClient,
    BillingMetricsShutdown,
}

impl ShutdownStep {
    #[must_use]
    pub const fn tolerated_message(self) -> Option<&'static str> {
        match self {
            Self::StopTokenRefresh => Some("Error stopping token refresh task"),
            Self::StopHealthWatchdog => Some("Error stopping DB health watchdog task"),
            Self::StopViewSetup => Some("Error stopping the spend view setup task"),
            Self::StopInFlightJobs => Some("Error stopping in-flight scheduled jobs"),
            Self::FlushSpendCounters => Some("Error flushing spend counters on shutdown"),
            Self::DrainSpendLogs => Some("Error flushing spend logs queue on shutdown"),
            Self::JoinConfigWorkers => Some("Error joining the config overlay worker threads"),
            Self::RemoveModelInfoJob
            | Self::PauseScheduledJobs
            | Self::StartShutdown
            | Self::WaitForDrain
            | Self::StopAudit
            | Self::DrainSpendProducer
            | Self::StopConfigSync
            | Self::StopAuthInvalidation
            | Self::DeregisterHeartbeat
            | Self::FlushGatewayRequests
            | Self::DisconnectDatabase
            | Self::DrainPostCallRedisBatches
            | Self::DisconnectResponseCache
            | Self::CloseJwtHandler
            | Self::CloseWriterClient
            | Self::BillingMetricsShutdown => None,
        }
    }
}
