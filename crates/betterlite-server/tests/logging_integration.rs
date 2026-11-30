#[cfg(test)]
#[path = "logging_integration/mod.rs"]
mod logging_integration;

// the other suites under tests/ compile here too, so the server test build runs fewer rustc processes at once (B10180)
#[cfg(test)]
#[path = "ptu_job.rs"]
mod ptu_job;

#[cfg(test)]
#[path = "text_streaming.rs"]
mod text_streaming_suite;

#[cfg(test)]
#[path = "worker_launch.rs"]
mod worker_launch_suite;
