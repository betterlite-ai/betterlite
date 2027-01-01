mod tests;

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Instant;

use serde::Deserialize;
use serde_json::Value;

use crate::dispatch::checkpoint;
use crate::error::GateError;
use crate::process::check_command;
use crate::spec::agents::{OutputMode, PLACEHOLDERS, Rung, Runner};

pub(crate) struct Invocation<'paths> {
    pub(crate) worktree: &'paths Path,
    pub(crate) git_common_dir: &'paths Path,
    pub(crate) net: &'paths Path,
    pub(crate) home: &'paths Path,
    pub(crate) sandbox_settings: &'paths Path,
    pub(crate) writable_roots: &'paths str,
    pub(crate) schema: &'paths Path,
    pub(crate) output: &'paths Path,
    pub(crate) instructions: &'paths Path,
    pub(crate) log: &'paths Path,
    pub(crate) prompt: &'paths str,
    pub(crate) session: Option<&'paths str>,
    pub(crate) model: &'paths str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) answer: Option<String>,
    pub(crate) session: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClaudeResult {
    structured_output: Option<Value>,
    result: Option<String>,
    session_id: Option<String>,
}

pub(crate) fn claude_reply(text: &str) -> Result<Reply, GateError> {
    if text.trim().is_empty() {
        return Ok(Reply {
            answer: None,
            session: None,
        });
    }
    let parsed: ClaudeResult = serde_json::from_str(text).map_err(|source| GateError::Json {
        what: "Claude's result".to_owned(),
        source,
    })?;
    let answer = match parsed.structured_output {
        Some(value) => Some(
            serde_json::to_string(&value).map_err(|source| GateError::Json {
                what: "Claude's structured output".to_owned(),
                source,
            })?,
        ),
        None => parsed
            .result
            .filter(|answer| answer.trim_start().starts_with('{')),
    };
    Ok(Reply {
        answer,
        session: parsed.session_id,
    })
}

fn expand(
    argument: &str,
    rung: &Rung,
    invocation: &Invocation<'_>,
    schema_text: &str,
) -> Result<String, GateError> {
    let mut values = vec![
        invocation.model,
        rung.effort.as_str(),
        schema_text,
        invocation.writable_roots,
    ];
    let paths = [
        invocation.worktree,
        invocation.schema,
        invocation.output,
        invocation.instructions,
        invocation.git_common_dir,
        invocation.home,
        invocation.sandbox_settings,
    ];
    for path in paths {
        let text = path.to_str().ok_or_else(|| GateError::Dispatch {
            task: String::new(),
            reason: format!("the path {} is not UTF-8", path.display()),
        })?;
        values.push(text);
    }
    values.push(invocation.session.unwrap_or_default());
    let mut expanded = argument.to_owned();
    for (name, value) in PLACEHOLDERS.iter().zip(values) {
        expanded = expanded.replace(&format!("{{{name}}}"), value);
    }
    Ok(expanded)
}

fn reply(mode: OutputMode, output: &Path, stdout: &Path) -> Result<Reply, GateError> {
    match mode {
        OutputMode::File if output.exists() => {
            let answer = fs::read_to_string(output).map_err(|source| GateError::Read {
                path: output.to_owned(),
                source,
            })?;
            Ok(Reply {
                answer: Some(answer).filter(|text| !text.trim().is_empty()),
                session: checkpoint::session(output)?,
            })
        }
        OutputMode::File => Ok(Reply {
            answer: None,
            session: checkpoint::session(output)?,
        }),
        OutputMode::ClaudeJson => {
            let text = fs::read_to_string(stdout).map_err(|source| GateError::Read {
                path: stdout.to_owned(),
                source,
            })?;
            claude_reply(&text)
        }
    }
}

fn spawn(
    runner: &Runner,
    rung: &Rung,
    invocation: &Invocation<'_>,
    arguments: &[String],
    stdout_path: &Path,
) -> Result<Child, GateError> {
    let stdout = File::create(stdout_path).map_err(|source| GateError::Write {
        path: stdout_path.to_owned(),
        source,
    })?;
    let log = File::create(invocation.log).map_err(|source| GateError::Write {
        path: invocation.log.to_owned(),
        source,
    })?;
    check_command("setpriv")
        .args([
            "--pdeathsig",
            "TERM",
            "--",
            "timeout",
            "--kill-after=60",
            &format!("{}m", rung.timeout_minutes),
            &runner.program,
        ])
        .args(arguments)
        .current_dir(invocation.worktree)
        .env("GATE_DISPATCHED", "1")
        .envs(run_env(runner, invocation)?)
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(log)
        .spawn()
        .map_err(|source| GateError::Spawn {
            program: runner.program.clone(),
            source,
        })
}

fn run_env(
    runner: &Runner,
    invocation: &Invocation<'_>,
) -> Result<Vec<(String, String)>, GateError> {
    let Some(file) = &runner.env_file else {
        return Ok(Vec::new());
    };
    let home_text = invocation
        .home
        .to_str()
        .ok_or_else(|| GateError::Dispatch {
            task: String::new(),
            reason: format!("the path {} is not UTF-8", invocation.home.display()),
        })?;
    let path = PathBuf::from(file.replace("{home}", home_text));
    let text = fs::read_to_string(&path).map_err(|source| GateError::Read {
        path: path.clone(),
        source,
    })?;
    env_pairs(&text, &path)
}

pub(crate) fn env_pairs(text: &str, path: &Path) -> Result<Vec<(String, String)>, GateError> {
    let mut pairs = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // the message names the line only, so a key never reaches a log
        let (name, value) = line.split_once('=').ok_or_else(|| GateError::Dispatch {
            task: String::new(),
            reason: format!(
                "line {} of {} is not NAME=VALUE",
                index.saturating_add(1),
                path.display()
            ),
        })?;
        let bare = value
            .strip_prefix('\'')
            .and_then(|inner| inner.strip_suffix('\''))
            .unwrap_or(value);
        pairs.push((name.to_owned(), bare.to_owned()));
    }
    Ok(pairs)
}

pub(crate) fn run(
    runner: &Runner,
    rung: &Rung,
    invocation: &Invocation<'_>,
) -> Result<Reply, GateError> {
    let schema_text = schema_text(invocation.schema)?;
    let template = match (invocation.session, runner.resume.as_ref()) {
        (Some(_), Some(resume)) => resume,
        (None, _) | (Some(_), None) => &runner.args,
    };
    let mut arguments = template
        .iter()
        .map(|argument| expand(argument, rung, invocation, &schema_text))
        .collect::<Result<Vec<String>, GateError>>()?;
    let planned = planned_session(runner, invocation, &mut arguments)?;
    checkpoint::begin(invocation.output, runner, rung, planned.as_deref())?;
    let stdout_path = invocation.output.with_extension("stdout");
    let failed = |source| GateError::Spawn {
        program: runner.program.clone(),
        source,
    };
    let started = Instant::now();
    let mut child = spawn(runner, rung, invocation, &arguments, &stdout_path)?;
    if let Some(mut input) = child.stdin.take() {
        input
            .write_all(invocation.prompt.as_bytes())
            .map_err(failed)?;
    }
    let status = child.wait().map_err(failed)?;
    checkpoint::finish(invocation.output, started.elapsed(), status.code())?;
    let mut reply = reply(runner.output, invocation.output, &stdout_path)?;
    if reply.session.is_none() {
        reply.session = checkpoint::session(invocation.output)?;
    }
    Ok(reply)
}

fn schema_text(path: &Path) -> Result<String, GateError> {
    let raw_schema = fs::read_to_string(path).map_err(|source| GateError::Read {
        path: path.to_owned(),
        source,
    })?;
    let mut schema: Value =
        serde_json::from_str(&raw_schema).map_err(|source| GateError::Json {
            what: "the answer schema".to_owned(),
            source,
        })?;
    // Claude's validator rejects the 2020-12 $schema marker and resolves the $defs refs fine without it
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
    }
    let text = serde_json::to_string(&schema).map_err(|source| GateError::Json {
        what: "the answer schema".to_owned(),
        source,
    })?;
    Ok(text)
}

fn planned_session(
    runner: &Runner,
    invocation: &Invocation<'_>,
    arguments: &mut Vec<String>,
) -> Result<Option<String>, GateError> {
    let planned = if invocation.session.is_none()
        && runner.resume.is_some()
        && Path::new(&runner.program)
            .file_name()
            .is_some_and(|name| name == "claude")
    {
        let path = Path::new("/proc/sys/kernel/random/uuid");
        let raw = fs::read_to_string(path).map_err(|source| GateError::Read {
            path: path.to_owned(),
            source,
        })?;
        let id = raw.trim().to_owned();
        arguments.extend(["--session-id".to_owned(), id.clone()]);
        Some(id)
    } else {
        invocation.session.map(str::to_owned)
    };
    Ok(planned)
}
