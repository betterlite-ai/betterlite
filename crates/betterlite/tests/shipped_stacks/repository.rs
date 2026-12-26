use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::de::DeserializeOwned;
use toml_edit::DocumentMut;

pub(super) struct Repository {
    pub(super) root: PathBuf,
    pub(super) packaging: PathBuf,
}

impl Repository {
    pub(super) fn open() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let packaging = root.join("packaging/docker");
        Self { root, packaging }
    }

    pub(super) fn yaml<T>(&self, relative: &str) -> T
    where
        T: DeserializeOwned,
    {
        let path = self.root.join(relative);
        let source =
            fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        serde_saphyr::from_str(&source)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    pub(super) fn toml(&self, relative: &str) -> DocumentMut {
        let path = self.root.join(relative);
        let source =
            fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        source
            .parse()
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }
}

pub(super) fn normalize(path: &Path) -> PathBuf {
    path.components()
        .fold(PathBuf::new(), |mut output, component| {
            match component {
                Component::ParentDir => {
                    output.pop();
                }
                Component::CurDir => {}
                Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                    output.push(component.as_os_str());
                }
            }
            output
        })
}
