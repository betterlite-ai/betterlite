#[cfg(test)]
// the suites under tests/ compile in this one binary, so the server test build runs fewer rustc processes at once (B10180)
#[path = "ptu_job.rs"]
mod ptu_job;

#[cfg(test)]
#[path = "text_streaming.rs"]
mod text_streaming_suite;

#[cfg(test)]
#[path = "worker_launch.rs"]
mod worker_launch_suite;
