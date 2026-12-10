use std::fs;
use std::mem;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(super) struct Instruction {
    pub(super) name: String,
    pub(super) arguments: String,
}

pub(super) struct Dockerfile {
    path: PathBuf,
    instructions: Vec<Instruction>,
}

impl Dockerfile {
    pub(super) fn read(path: &Path) -> Self {
        let source =
            fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        Self {
            path: path.to_path_buf(),
            instructions: instructions(&source, path),
        }
    }

    pub(super) fn rust_tags(&self) -> Vec<&str> {
        self.instructions
            .iter()
            .filter(|line| line.name == "FROM")
            .filter_map(|line| {
                line.arguments
                    .split_whitespace()
                    .find(|word| !word.starts_with("--"))
                    .and_then(|image| image.strip_prefix("rust:"))
            })
            .collect()
    }

    pub(super) fn local_sources(&self, instruction: &str) -> Vec<&str> {
        self.instructions
            .iter()
            .filter(|line| line.name == instruction)
            .flat_map(|line| {
                let words = line.arguments.split_whitespace().collect::<Vec<_>>();
                if words.iter().any(|word| word.starts_with("--from")) {
                    return Vec::new();
                }
                let mut paths = words
                    .into_iter()
                    .skip_while(|word| word.starts_with("--"))
                    .collect::<Vec<_>>();
                assert!(
                    !paths.first().is_some_and(|word| word.starts_with('[')),
                    "{}: JSON-array {instruction} must be checked explicitly: {}",
                    self.path.display(),
                    line.arguments
                );
                assert!(
                    paths.len() >= 2,
                    "{}: invalid {instruction}: {}",
                    self.path.display(),
                    line.arguments
                );
                paths.pop();
                paths
                    .into_iter()
                    .map(|source| source.trim_start_matches("./").trim_end_matches('/'))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub(super) fn array(&self, instruction: &str) -> Vec<String> {
        let line = self
            .instructions
            .iter()
            .rev()
            .find(|line| line.name == instruction)
            .unwrap_or_else(|| panic!("{}: missing {instruction}", self.path.display()));
        serde_json::from_str(&line.arguments).unwrap_or_else(|error| {
            panic!("{}: invalid {instruction}: {error}", self.path.display())
        })
    }

    pub(super) fn selected_stage(&self, target: Option<&str>) -> &str {
        let stages = self
            .instructions
            .iter()
            .filter(|line| line.name == "FROM")
            .map(|line| {
                let words = line.arguments.split_whitespace().collect::<Vec<_>>();
                words
                    .windows(2)
                    .find(|pair| pair[0].eq_ignore_ascii_case("AS"))
                    .map(|pair| pair[1])
            })
            .collect::<Vec<_>>();
        if let Some(name) = target {
            return stages
                .iter()
                .flatten()
                .copied()
                .find(|stage| *stage == name)
                .unwrap_or_else(|| panic!("{}: missing stage {name}", self.path.display()));
        }
        stages
            .last()
            .copied()
            .flatten()
            .unwrap_or_else(|| panic!("{}: last FROM must name its stage", self.path.display()))
    }

    pub(super) fn copies_from(&self, stage: &str) -> bool {
        let flag = format!("--from={stage}");
        self.instructions.iter().any(|line| {
            line.name == "COPY" && line.arguments.split_whitespace().any(|word| word == flag)
        })
    }
}

fn instructions(source: &str, path: &Path) -> Vec<Instruction> {
    let (pending, lines) = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .fold(
            (String::new(), Vec::new()),
            |(mut pending, mut lines), line| {
                if let Some(fragment) = line.strip_suffix('\\') {
                    pending.push_str(fragment);
                    pending.push(' ');
                } else {
                    pending.push_str(line);
                    let complete = mem::take(&mut pending);
                    let (name, arguments) =
                        complete.split_once(char::is_whitespace).unwrap_or_else(|| {
                            panic!(
                                "{}: instruction needs arguments: {complete}",
                                path.display()
                            )
                        });
                    lines.push(Instruction {
                        name: name.to_ascii_uppercase(),
                        arguments: arguments.trim().to_owned(),
                    });
                }
                (pending, lines)
            },
        );
    assert!(
        pending.is_empty(),
        "{}: Dockerfile ends in a line continuation",
        path.display()
    );
    lines
}
