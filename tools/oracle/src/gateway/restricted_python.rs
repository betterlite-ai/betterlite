use std::env::{join_paths, split_paths};
use std::ffi::OsStr;
use std::fs;
use std::io::{Error, ErrorKind};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use tempfile::Builder;

use crate::OracleError;

const PACKAGE: &str = "RestrictedPython";
const PYTHON_PATH: &str = "PYTHONPATH";

mod tests;

// The link sits alone in its folder, so the gateway's Python sees RestrictedPython and nothing else of the venv
pub(crate) fn restricted_python_dir(root: &Path) -> Result<PathBuf, OracleError> {
    let package = venv_package(root)?;
    let directory = root.join("target/oracle-restricted-python");
    fs::create_dir_all(&directory).map_err(|source| OracleError::Filesystem {
        path: directory.clone(),
        source,
    })?;
    let link = directory.join(PACKAGE);
    if fs::read_link(&link).is_ok_and(|current| current == package) {
        return Ok(directory);
    }
    // a parallel run may replace the link at the same moment, so it is renamed into place, never removed first
    let staged = Builder::new()
        .prefix(".restricted-python-")
        .make_in(&directory, |path| symlink(&package, path))
        .map_err(|source| OracleError::Filesystem {
            path: directory.clone(),
            source,
        })?;
    staged
        .into_temp_path()
        .persist(&link)
        .map_err(|failure| OracleError::Filesystem {
            path: link,
            source: failure.error,
        })?;
    Ok(directory)
}

fn venv_package(root: &Path) -> Result<PathBuf, OracleError> {
    let library = root.join("tools/oracle/litellm/.venv/lib");
    let entries = fs::read_dir(&library).map_err(|source| OracleError::Filesystem {
        path: library.clone(),
        source,
    })?;
    let mut packages = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("python"))
        })
        .map(|entry| entry.path().join("site-packages").join(PACKAGE))
        .filter(|package| package.is_dir());
    let package = packages.next().ok_or_else(|| OracleError::Filesystem {
        source: Error::new(
            ErrorKind::NotFound,
            format!("{} holds no RestrictedPython package", library.display()),
        ),
        path: library.clone(),
    })?;
    if packages.next().is_some() {
        return Err(OracleError::Filesystem {
            path: library,
            source: Error::other("more than one Python folder holds RestrictedPython"),
        });
    }
    Ok(package)
}

// A PYTHONPATH the case already set stays first, so its own modules win over the venv's
pub(crate) fn add_to_python_path(
    env: &mut Vec<(String, String)>,
    directory: &Path,
) -> Result<(), OracleError> {
    let present = env.iter().position(|(name, _)| name == PYTHON_PATH);
    let mut entries: Vec<PathBuf> =
        present
            .and_then(|index| env.get(index))
            .map_or_else(Vec::new, |(_, value)| {
                split_paths(OsStr::new(value))
                    .filter(|entry| !entry.as_os_str().is_empty())
                    .collect()
            });
    entries.push(directory.to_owned());
    let joined = join_paths(entries).map_err(|source| OracleError::Filesystem {
        path: directory.to_owned(),
        source: Error::other(source),
    })?;
    let value = joined
        .into_string()
        .map_err(|_unreadable| OracleError::Filesystem {
            path: directory.to_owned(),
            source: Error::other("the PYTHONPATH is not UTF-8"),
        })?;
    match present.and_then(|index| env.get_mut(index)) {
        Some(entry) => entry.1 = value,
        None => env.push((PYTHON_PATH.to_owned(), value)),
    }
    Ok(())
}
