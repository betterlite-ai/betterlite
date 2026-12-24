mod tests;

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use camino::Utf8PathBuf;
use clap::Args;
use determinator::Determinator;
use determinator::rules::{DeterminatorRules, PathMatch};
use guppy::CargoMetadata;
use guppy::graph::{DependencyDirection, PackageGraph, PackageMetadata};

use crate::error::GateError;
use crate::facts::resolve_base;
use crate::git::git;
use crate::process::check_command;

pub(crate) const RULES: &str = include_str!("affected/rules.toml");
// .github/scripts/test-seconds.sh writes it from a main run, and a package it lacks counts as one second
const SECONDS: &str = ".config/test-seconds.toml";

#[derive(Clone, Copy, Args)]
pub(crate) struct Shard {
    #[arg(
        long = "shard",
        requires = "count",
        value_name = "I",
        help = "Print only shard I: the packages split over the --shards count by the test seconds in .config/test-seconds.toml, largest first onto the lightest shard; with --edited, a package over an even share puts every package on every shard and nextest's --partition splits the tests"
    )]
    pub(crate) index: Option<u16>,
    #[arg(
        long = "shards",
        requires = "index",
        value_name = "N",
        help = "How many shards --shard splits the packages over"
    )]
    pub(crate) count: Option<u16>,
}

pub(crate) fn affected(
    root: &Path,
    only_edited: bool,
    shard: Shard,
) -> Result<Vec<String>, GateError> {
    let split = shard.index.zip(shard.count);
    if let Some((index, count)) = split.filter(|&(index, count)| index == 0 || index > count) {
        return Err(GateError::Shard { index, count });
    }
    let all = env::var_os("GATE_ALL_TESTS").is_some_and(|value| !value.is_empty());
    if all && split.is_none() {
        return Ok(vec!["--workspace".to_owned()]);
    }
    let graph = package_graph(root)?;
    let workspace = graph.workspace();
    let names: Vec<String> = if all {
        workspace
            .iter()
            .map(|package| package.name().to_owned())
            .collect()
    } else {
        packages(root, &resolve_base(root)?, &graph, only_edited)?
    };
    let members = workspace.iter().len();
    let Some((index, count)) = split else {
        return Ok(arguments(
            members,
            names.iter().map(String::as_str).collect(),
        ));
    };
    Ok(shard_arguments(
        members,
        &names,
        &test_seconds(root)?,
        (index, count),
        only_edited,
    ))
}

fn test_seconds(root: &Path) -> Result<BTreeMap<String, u64>, GateError> {
    let path = root.join(SECONDS);
    let text = fs::read_to_string(&path).map_err(|source| GateError::Read {
        path: path.clone(),
        source,
    })?;
    toml::from_str(&text).map_err(|source| GateError::Toml {
        path,
        source: Box::new(source),
    })
}

fn packages(
    root: &Path,
    base: &str,
    new: &PackageGraph,
    only_edited: bool,
) -> Result<Vec<String>, GateError> {
    let mut changed = changed_paths(root, base)?;
    let snapshot = tempfile::tempdir().map_err(|source| GateError::Write {
        path: env::temp_dir(),
        source,
    })?;
    let unpacked = unpack_base(root, base, snapshot.path())?;
    // determinator marks every package for any root Cargo.toml edit, but a [workspace.dependencies] edit changes a package only through the dependencies it resolves, and the graph diff below compares those (B4711 tested the whole workspace on 11-16)
    if manifest_without_dependencies(&unpacked)? == manifest_without_dependencies(root)? {
        changed.retain(|path| path != "Cargo.toml");
    }
    let old = package_graph(&unpacked)?;
    let rules = DeterminatorRules::parse(RULES).map_err(|source| GateError::Affected {
        what: "the affected-package rules".to_owned(),
        source: Box::new(source),
    })?;
    let mut determinator = Determinator::new(&old, new);
    determinator
        .set_rules(&rules)
        .map_err(|source| GateError::Affected {
            what: "the affected-package rules".to_owned(),
            source: Box::new(source),
        })?;
    // determinator marks every package for a file no package owns and no rule names, so B7770's ui/vscode-extension change tested the whole workspace on one runner (11-16); the full set keeps that, edited drops the file
    if only_edited {
        changed.retain(|path| determinator.match_path(path, |_| {}) != PathMatch::NoMatches);
    }
    determinator.add_changed_paths(&changed);
    let computed = determinator.compute();
    // the summary diff also marks every package whose dependencies gained a feature, 130 packages for B4711 adding blake2 on 11-16, so edited means the files it changed
    let selected = if only_edited {
        computed.path_changed_set
    } else {
        computed.affected_set
    };
    Ok(selected
        .packages(DependencyDirection::Forward)
        .filter(PackageMetadata::in_workspace)
        .map(|package| package.name().to_owned())
        .collect())
}

// each shard computes the split on its own, so ties go by name
fn share(mut weighted: Vec<(u64, &str)>, index: usize, count: usize) -> Vec<&str> {
    weighted.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(right.1)));
    let mut loads = vec![0_u64; count];
    let mut mine = Vec::new();
    for (weight, name) in weighted {
        let Some((bin, load)) = loads.iter_mut().enumerate().min_by_key(|entry| *entry.1) else {
            break;
        };
        *load = load.saturating_add(weight);
        if bin.saturating_add(1) == index {
            mine.push(name);
        }
    }
    mine
}

// packing cannot balance a package heavier than an even share, and the queue stops an edited run at 60 minutes (#4007 on 12-11), so there every shard takes every package and nextest splits the tests
pub(crate) fn shard_arguments(
    members: usize,
    names: &[String],
    seconds: &BTreeMap<String, u64>,
    (index, count): (u16, u16),
    only_edited: bool,
) -> Vec<String> {
    let weighted: Vec<(u64, &str)> = names
        .iter()
        .map(|name| {
            (
                seconds.get(name).copied().unwrap_or(1).max(1),
                name.as_str(),
            )
        })
        .collect();
    let total = weighted
        .iter()
        .map(|entry| entry.0)
        .fold(0, u64::saturating_add);
    let heaviest = weighted
        .iter()
        .copied()
        .max()
        .filter(|entry| entry.0.saturating_mul(u64::from(count)) > total);
    let Some(heavy) = heaviest else {
        return arguments(
            members,
            share(weighted, usize::from(index), usize::from(count)),
        );
    };
    if !only_edited {
        return heavy_shards(members, weighted, heavy, total, (index, count));
    }
    arguments(members, names.iter().map(String::as_str).collect())
        .into_iter()
        .map(|flags| format!("{flags} --partition count:{index}/{count}"))
        .collect()
}

// a part with under ten minutes of tests saves less than the extra build of the package it repeats
const LEAST_PART_SECONDS: u64 = 600;

// a full run gives the heavy package its rounded share of the shards and nextest splits its tests there, so only those shards build it; betterlite-server alone on one shard ran past 120 minutes in runs 50884251539, 50950752696 and 51123915614
fn heavy_shards(
    members: usize,
    weighted: Vec<(u64, &str)>,
    (heavy_seconds, heavy): (u64, &str),
    total: u64,
    (index, count): (u16, u16),
) -> Vec<String> {
    let rest: Vec<(u64, &str)> = weighted
        .into_iter()
        .filter(|entry| entry.1 != heavy)
        .collect();
    let most = if rest.is_empty() {
        count
    } else {
        count.saturating_sub(1)
    };
    let rounded = heavy_seconds
        .saturating_mul(u64::from(count))
        .saturating_mul(2)
        .saturating_add(total)
        .checked_div(total.saturating_mul(2))
        .unwrap_or(1)
        .min(heavy_seconds.checked_div(LEAST_PART_SECONDS).unwrap_or(1))
        .max(1);
    let taken = u16::try_from(rounded).unwrap_or(most).min(most);
    if index > taken {
        return arguments(
            members,
            share(
                rest,
                usize::from(index.saturating_sub(taken)),
                usize::from(count.saturating_sub(taken)),
            ),
        );
    }
    let whole = arguments(members, vec![heavy]);
    if taken < 2 {
        return whole;
    }
    whole
        .into_iter()
        .map(|flags| format!("{flags} --partition count:{index}/{taken}"))
        .collect()
}

pub(crate) fn arguments(members: usize, mut names: Vec<&str>) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    if names.len() == members {
        return vec!["--workspace".to_owned()];
    }
    names.sort_unstable();
    let flags: Vec<String> = names.iter().map(|name| format!("-p {name}")).collect();
    vec![flags.join(" ")]
}

fn unpack_base(root: &Path, base: &str, scratch: &Path) -> Result<PathBuf, GateError> {
    let archive = scratch.join("base.tar");
    let archive_text = archive.display().to_string();
    git(
        root,
        &["archive", "--format=tar", "-o", &archive_text, base],
    )?;
    let unpacked = scratch.join("base");
    fs::create_dir_all(&unpacked).map_err(|source| GateError::Write {
        path: unpacked.clone(),
        source,
    })?;
    let unpacked_text = unpacked.display().to_string();
    finish("tar", &["-xf", &archive_text, "-C", &unpacked_text], root)?;
    Ok(unpacked)
}

fn changed_paths(root: &Path, base: &str) -> Result<Vec<Utf8PathBuf>, GateError> {
    let tracked = git(root, &["diff", "--name-only", "--no-renames", base])?;
    let untracked = git(root, &["ls-files", "--others", "--exclude-standard"])?;
    Ok(tracked
        .lines()
        .chain(untracked.lines())
        .map(Utf8PathBuf::from)
        .collect())
}

fn package_graph(directory: &Path) -> Result<PackageGraph, GateError> {
    // not offline: the base can need crates the change dropped from Cargo.lock, and the runner never fetched them
    let output = check_command("cargo")
        .args(["metadata", "--format-version", "1", "--locked"])
        .current_dir(directory)
        .output()
        .map_err(|source| GateError::Spawn {
            program: "cargo metadata".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(GateError::Failed {
            program: format!("cargo metadata in {}", directory.display()),
            stderr: String::from_utf8(output.stderr)
                .unwrap_or_default()
                .trim()
                .to_owned(),
        });
    }
    let json = String::from_utf8(output.stdout).map_err(|source| GateError::Utf8 {
        what: "cargo metadata".to_owned(),
        source,
    })?;
    CargoMetadata::parse_json(json)
        .and_then(CargoMetadata::build_graph)
        .map_err(|source| GateError::Affected {
            what: format!("the package graph of {}", directory.display()),
            source: Box::new(source),
        })
}

pub(crate) fn finish(program: &str, args: &[&str], directory: &Path) -> Result<(), GateError> {
    let output = check_command(program)
        .args(args)
        .current_dir(directory)
        .output()
        .map_err(|source| GateError::Spawn {
            program: program.to_owned(),
            source,
        })?;
    if output.status.success() {
        return Ok(());
    }
    Err(GateError::Failed {
        program: program.to_owned(),
        stderr: String::from_utf8(output.stderr)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    })
}

fn manifest_without_dependencies(folder: &Path) -> Result<toml::Table, GateError> {
    let path = folder.join("Cargo.toml");
    let text = fs::read_to_string(&path).map_err(|source| GateError::Read {
        path: path.clone(),
        source,
    })?;
    let mut manifest: toml::Table = toml::from_str(&text).map_err(|source| GateError::Toml {
        path,
        source: Box::new(source),
    })?;
    if let Some(toml::Value::Table(workspace)) = manifest.get_mut("workspace") {
        workspace.remove("dependencies");
    }
    Ok(manifest)
}
