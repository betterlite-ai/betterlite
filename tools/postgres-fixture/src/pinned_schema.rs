use std::io;
use std::path::{Component, Path, PathBuf};
use std::str::{self, Utf8Error};

use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::fs;

const MANIFEST_DIGEST: &str = "c2a1e005f73eda0bb5f5496f90299688872f1e56e71f749b52d81009eae0d5ee";
const FIXTURES: &str = "../../crates/betterlite-db/src/schema_contract/fixtures";

#[derive(Debug, Error)]
pub enum PinnedSchemaError {
    #[error("pinned schema manifest {path} cannot be read: {source}")]
    ManifestRead {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("pinned schema manifest is not UTF-8: {source}")]
    ManifestUtf8 {
        #[source]
        source: Utf8Error,
    },
    #[error("pinned schema manifest digest {digest} is not the pinned digest")]
    ManifestDigest { digest: String },
    #[error("pinned schema manifest line {line} is not a sha256 digest and filename")]
    ManifestLine { line: usize },
    #[error("pinned schema filename {name:?} is outside the pinned sql directory")]
    UnsafeFilename { name: String },
    #[error("pinned schema file {file} cannot be read: {source}")]
    SqlRead {
        file: String,
        #[source]
        source: io::Error,
    },
    #[error("pinned schema file {file} digest {digest} is not the pinned digest")]
    SqlDigest { file: String, digest: String },
    #[error("pinned schema file {file} is not UTF-8: {source}")]
    SqlUtf8 {
        file: String,
        #[source]
        source: Utf8Error,
    },
}

// every file is checked before the first statement runs, so a changed schema never half-applies
pub async fn statements() -> Result<Vec<String>, PinnedSchemaError> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES);
    let manifest_path = root.join("sql.sha256");
    let manifest = match fs::read(&manifest_path).await {
        Ok(manifest) => manifest,
        Err(source) => {
            return Err(PinnedSchemaError::ManifestRead {
                path: manifest_path,
                source,
            });
        }
    };
    let digest = hex::encode(Sha256::digest(&manifest));
    if digest != MANIFEST_DIGEST {
        return Err(PinnedSchemaError::ManifestDigest { digest });
    }
    let text =
        str::from_utf8(&manifest).map_err(|source| PinnedSchemaError::ManifestUtf8 { source })?;
    let sql_root = root.join("sql");
    let mut statements = Vec::new();
    for (number, line) in (1_usize..).zip(text.lines()) {
        statements.push(verified_statement(&sql_root, line, number).await?);
    }
    Ok(statements)
}

async fn verified_statement(
    sql_root: &Path,
    line: &str,
    number: usize,
) -> Result<String, PinnedSchemaError> {
    let (expected, file) = line
        .split_once("  ")
        .ok_or(PinnedSchemaError::ManifestLine { line: number })?;
    let path = confined_path(sql_root, file)?;
    let bytes = fs::read(&path)
        .await
        .map_err(|source| PinnedSchemaError::SqlRead {
            file: file.to_owned(),
            source,
        })?;
    let digest = hex::encode(Sha256::digest(&bytes));
    if digest != expected {
        return Err(PinnedSchemaError::SqlDigest {
            file: file.to_owned(),
            digest,
        });
    }
    let text = str::from_utf8(&bytes).map_err(|source| PinnedSchemaError::SqlUtf8 {
        file: file.to_owned(),
        source,
    })?;
    Ok(text.to_owned())
}

fn confined_path(sql_root: &Path, file: &str) -> Result<PathBuf, PinnedSchemaError> {
    let mut components = Path::new(file).components();
    let confined =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    if !confined {
        return Err(PinnedSchemaError::UnsafeFilename {
            name: file.to_owned(),
        });
    }
    Ok(sql_root.join(file))
}

mod tests;
