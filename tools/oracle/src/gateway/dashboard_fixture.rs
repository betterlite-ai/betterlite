use std::fs;
use std::io;
use std::path::Path;

use super::GatewayInput;
use crate::OracleError;

mod tests;

const MARKER: &str = ".oracle-dashboard-fixture";
const VARIABLE: &str = "LITELLM_UI_PATH";
const READY: &str = "tools/oracle/fixtures/dashboard-static/ready";
const FLAT: &str = "tools/oracle/fixtures/dashboard-static/flat";

pub(super) fn stage_dashboard(
    env: &mut [(String, String)],
    group: &Path,
    log: &str,
) -> Result<(), OracleError> {
    let Some((_, value)) = env.iter_mut().find(|(name, _)| name == VARIABLE) else {
        return Ok(());
    };
    if !matches!(value.as_str(), READY | FLAT) {
        return Ok(());
    }
    let export = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(value.as_str());
    let path = group.join(format!("{log}.ui"));
    let bundle = path.join("bundle");
    // A pre-existing directory belongs to another run and must never receive our cleanup marker.
    let absolute = fs::DirBuilder::new()
        .create(&path)
        .and_then(|()| fs::write(path.join(MARKER), ""))
        .and_then(|()| copy_export(&export, &bundle))
        .and_then(|()| bundle.canonicalize())
        .map_err(|source| OracleError::Filesystem {
            path: path.clone(),
            source,
        })?;
    *value = absolute
        .into_os_string()
        .into_string()
        .map_err(|_name| OracleError::Filesystem {
            path,
            source: io::Error::other("dashboard fixture path is not UTF-8"),
        })?;
    Ok(())
}

fn copy_export(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for item in fs::read_dir(source)? {
        let entry = item?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_export(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

// The HTTP runner holds both inputs until the two gateway processes have stopped.
impl Drop for GatewayInput<'_> {
    fn drop(&mut self) {
        if !matches!(
            self.case_env.get(VARIABLE).map(String::as_str),
            Some(READY | FLAT)
        ) {
            return;
        }
        for directory in ["litellm.log.ui", "betterlite.log.ui"] {
            let path = self.group_dir.join(directory);
            if !path.join(MARKER).is_file() {
                continue;
            }
            if let Err(error) = fs::remove_dir_all(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, path = %path.display(), "cannot clean up dashboard fixture");
            }
        }
    }
}
