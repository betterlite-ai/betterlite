use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::runtime::Builder;

use crate::proxy_cli::deps::{CliIo, CliParts};
use crate::proxy_cli::run_cli;

use super::doubles::{
    Recorder, RecordingProber, RecordingRunner, RecordingServe, RecordingShutdown, RecordingStartup,
};

pub(crate) struct Outcome {
    pub(crate) code: ExitCode,
    pub(crate) output: String,
    pub(crate) stderr: String,
    pub(crate) environment: BTreeMap<String, String>,
}

pub(crate) fn run(args: &[&str], env: &[(&str, &str)], parts: &CliParts) -> Outcome {
    let (io, output, stderr) = CliIo::buffered();
    let mut environment: BTreeMap<String, String> = env
        .iter()
        .map(|(name, value)| (String::from(*name), String::from(*value)))
        .collect();
    environment
        .entry("NO_COLOR".to_owned())
        .or_insert_with(|| "1".to_owned());
    let command_line: Vec<String> = args.iter().map(|arg| String::from(*arg)).collect();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let code = runtime.block_on(run_cli(&command_line, &mut environment, &io, parts));
    Outcome {
        code,
        output: output.text(),
        stderr: stderr.text(),
        environment,
    }
}

pub(crate) fn serving_parts(recorder: &Recorder) -> CliParts {
    CliParts {
        prober: Some(Arc::new(RecordingProber {
            busy: false,
            recorder: recorder.clone(),
        })),
        startup: Some(Arc::new(RecordingStartup {
            recorder: recorder.clone(),
        })),
        shutdown: Some(Arc::new(RecordingShutdown {
            recorder: recorder.clone(),
        })),
        serve: Some(Arc::new(RecordingServe {
            recorder: recorder.clone(),
        })),
        lifespan: Some(Arc::new(RecordingRunner {
            recorder: recorder.clone(),
        })),
        ..CliParts::default()
    }
}

pub(crate) fn positions(entries: &[String], prefix: &str) -> Option<usize> {
    entries.iter().position(|entry| entry.starts_with(prefix))
}
