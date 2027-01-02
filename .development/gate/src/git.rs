mod tests;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::error::GateError;

pub(crate) fn git(directory: &Path, args: &[&str]) -> Result<String, GateError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|source| GateError::Spawn {
            program: "git".to_owned(),
            source,
        })?;
    let Output {
        status,
        stdout,
        stderr,
    } = output;
    if !status.success() {
        let errors = String::from_utf8(stderr)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let printed = if errors.is_empty() {
            String::from_utf8(stdout)
                .unwrap_or_default()
                .trim()
                .to_owned()
        } else {
            errors
        };
        return Err(GateError::Git {
            args: args.join(" "),
            status,
            output: printed,
        });
    }
    String::from_utf8(stdout).map_err(|source| GateError::Utf8 {
        what: format!("git {}", args.join(" ")),
        source,
    })
}

pub(crate) fn common_dir(directory: &Path) -> Result<PathBuf, GateError> {
    let common = git(
        directory,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(common.trim()))
}

pub(crate) fn coordinator(directory: &Path) -> Result<PathBuf, GateError> {
    if let Ok(configured) = git(directory, &["config", "--get", "betterlite.coordinator"]) {
        let path = PathBuf::from(configured.trim());
        if path.is_absolute() {
            return Ok(path);
        }
        return Err(GateError::Dispatch {
            task: String::new(),
            reason: "betterlite.coordinator must be absolute".to_owned(),
        });
    }
    common_dir(directory)
}
