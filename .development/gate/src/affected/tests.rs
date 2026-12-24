#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use determinator::rules::DeterminatorRules;

use crate::affected::{
    RULES, Shard, affected, arguments, package_graph, packages, shard_arguments,
};
use crate::error::GateError;
use crate::git::git;

const LOCK: &str = "version = 4\n\n[[package]]\nname = \"alpha\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"beta\"\nversion = \"0.0.0\"\ndependencies = [\n \"alpha\",\n]\n\n[[package]]\nname = \"betterlite-dashboard-browser\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"gamma\"\nversion = \"0.0.0\"\n";

fn member(root: &Path, name: &str, dependency: &str) {
    fs::create_dir_all(root.join(name).join("src")).unwrap();
    fs::write(root.join(name).join("src/lib.rs"), "\n").unwrap();
    fs::write(
        root.join(name).join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\n{dependency}"),
    )
    .unwrap();
}

fn commit(root: &Path) -> String {
    git(root, &["add", "."]).unwrap();
    git(
        root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test.com",
            "commit",
            "-qm",
            "change",
        ],
    )
    .unwrap();
    git(root, &["rev-parse", "HEAD"]).unwrap().trim().to_owned()
}

fn workspace(root: &Path) -> String {
    git(root, &["init", "--quiet", "-b", "main"]).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"alpha\", \"beta\", \"betterlite-dashboard-browser\", \"gamma\"]\nresolver = \"3\"\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), LOCK).unwrap();
    member(root, "alpha", "");
    member(root, "beta", "alpha = { path = \"../alpha\" }\n");
    // rules.toml marks this package by name, and determinator fails on a name the workspace lacks
    member(root, "betterlite-dashboard-browser", "");
    member(root, "gamma", "");
    commit(root)
}

#[test]
fn only_edited_leaves_out_the_packages_that_depend_on_the_edit() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let base = workspace(root);
    fs::write(root.join("alpha/src/lib.rs"), "pub const A: u8 = 1;\n").unwrap();
    commit(root);
    let graph = package_graph(root).unwrap();
    let mut affected = packages(root, &base, &graph, false).unwrap();
    affected.sort_unstable();
    assert_eq!(affected, vec!["alpha".to_owned(), "beta".to_owned()]);
    assert_eq!(
        packages(root, &base, &graph, true).unwrap(),
        vec!["alpha".to_owned()]
    );
}

#[test]
fn a_packaging_change_selects_no_package() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let base = workspace(root);
    fs::create_dir_all(root.join("packaging/helm/betterlite-helm")).unwrap();
    fs::write(
        root.join("packaging/helm/betterlite-helm/Chart.yaml"),
        "name: betterlite-helm\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("packaging/terraform-provider")).unwrap();
    fs::write(
        root.join("packaging/terraform-provider/main.go"),
        "package main\n",
    )
    .unwrap();
    commit(root);
    let graph = package_graph(root).unwrap();
    assert!(packages(root, &base, &graph, false).unwrap().is_empty());
    assert!(packages(root, &base, &graph, true).unwrap().is_empty());
}

#[test]
fn no_affected_package_prints_nothing() {
    assert!(arguments(3, Vec::new()).is_empty());
}

#[test]
fn every_member_affected_runs_the_workspace() {
    assert_eq!(
        arguments(2, vec!["betterlite-http", "betterlite"]),
        vec!["--workspace".to_owned()]
    );
}

#[test]
fn some_members_affected_print_sorted_package_flags() {
    assert_eq!(
        arguments(5, vec!["betterlite-oracle", "betterlite-a2a"]),
        vec!["-p betterlite-a2a -p betterlite-oracle".to_owned()]
    );
}

#[test]
fn the_rules_parse() {
    DeterminatorRules::parse(RULES).unwrap();
}

#[test]
fn shards_take_the_largest_package_first_onto_the_lightest_shard() {
    let names: Vec<String> = ["e", "d", "c", "b", "a"].map(str::to_owned).to_vec();
    let seconds = BTreeMap::from([
        ("a".to_owned(), 10),
        ("b".to_owned(), 6),
        ("c".to_owned(), 5),
        ("d".to_owned(), 4),
        ("unused".to_owned(), 50),
    ]);
    assert_eq!(
        shard_arguments(9, &names, &seconds, (1, 2), false),
        vec!["-p a -p d"]
    );
    assert_eq!(
        shard_arguments(9, &names, &seconds, (2, 2), false),
        vec!["-p b -p c -p e"]
    );
    assert_eq!(
        shard_arguments(9, &names, &seconds, (3, 3), false),
        vec!["-p c -p d"]
    );
}

#[test]
fn equal_shares_go_by_name_whatever_order_the_packages_come_in() {
    let seconds = BTreeMap::from([
        ("x".to_owned(), 3),
        ("y".to_owned(), 3),
        ("z".to_owned(), 0),
    ]);
    for names in [["x", "y", "z"], ["z", "y", "x"]] {
        let owned: Vec<String> = names.map(str::to_owned).to_vec();
        assert_eq!(
            shard_arguments(9, &owned, &seconds, (1, 2), false),
            vec!["-p x -p z"]
        );
        assert_eq!(
            shard_arguments(9, &owned, &seconds, (2, 2), false),
            vec!["-p y"]
        );
    }
}

#[test]
fn an_edited_package_over_an_even_share_runs_on_every_shard_split_by_nextest() {
    let names: Vec<String> = ["light", "heavy"].map(str::to_owned).to_vec();
    let seconds = BTreeMap::from([("heavy".to_owned(), 90), ("light".to_owned(), 10)]);
    assert_eq!(
        shard_arguments(5, &names, &seconds, (2, 2), true),
        vec!["-p heavy -p light --partition count:2/2"]
    );
    assert_eq!(
        shard_arguments(5, &names, &seconds, (2, 2), false),
        vec!["-p light"]
    );
    assert_eq!(
        shard_arguments(5, &names, &seconds, (1, 1), true),
        vec!["-p heavy -p light"]
    );
}

#[test]
fn a_full_run_splits_a_heavy_package_over_its_share_of_the_shards() {
    let names: Vec<String> = ["c", "heavy", "a", "b"].map(str::to_owned).to_vec();
    let seconds = BTreeMap::from([
        ("a".to_owned(), 1000),
        ("b".to_owned(), 1000),
        ("c".to_owned(), 1000),
        ("heavy".to_owned(), 3000),
    ]);
    let shards: Vec<Vec<String>> = (1..=6)
        .map(|index| shard_arguments(9, &names, &seconds, (index, 6), false))
        .collect();
    assert_eq!(
        shards,
        [
            vec!["-p heavy --partition count:1/3"],
            vec!["-p heavy --partition count:2/3"],
            vec!["-p heavy --partition count:3/3"],
            vec!["-p a"],
            vec!["-p b"],
            vec!["-p c"],
        ]
    );
}

#[test]
fn a_heavy_package_under_ten_minutes_a_part_stays_on_one_shard() {
    let names: Vec<String> = ["heavy", "light"].map(str::to_owned).to_vec();
    let seconds = BTreeMap::from([("heavy".to_owned(), 900), ("light".to_owned(), 100)]);
    assert_eq!(
        shard_arguments(9, &names, &seconds, (1, 4), false),
        vec!["-p heavy"]
    );
    assert_eq!(
        shard_arguments(9, &names, &seconds, (2, 4), false),
        vec!["-p light"]
    );
    assert!(shard_arguments(9, &names, &seconds, (3, 4), false).is_empty());
}

#[test]
fn edited_packages_that_pack_evenly_stay_whole() {
    let names: Vec<String> = ["a", "b", "heavy"].map(str::to_owned).to_vec();
    let seconds = BTreeMap::from([
        ("a".to_owned(), 30),
        ("b".to_owned(), 20),
        ("heavy".to_owned(), 50),
    ]);
    assert_eq!(
        shard_arguments(5, &names, &seconds, (1, 2), true),
        vec!["-p heavy"]
    );
    assert_eq!(
        shard_arguments(5, &names, &seconds, (2, 2), true),
        vec!["-p a -p b"]
    );
    assert!(shard_arguments(5, &[], &seconds, (1, 2), true).is_empty());
}

#[test]
fn a_shard_is_one_of_n() {
    assert_eq!(
        shard_arguments(9, &["only".to_owned()], &BTreeMap::new(), (6, 6), false),
        Vec::<String>::new()
    );
    for (index, count) in [(0, 6), (7, 6), (1, 0)] {
        let shard = Shard {
            index: Some(index),
            count: Some(count),
        };
        assert!(
            matches!(
                affected(Path::new("no-such-checkout"), false, shard),
                Err(GateError::Shard { .. })
            ),
            "{index} of {count}"
        );
    }
}

#[test]
fn a_root_manifest_edit_marks_every_package_unless_it_only_touches_workspace_dependencies() {
    let everything = ["alpha", "beta", "betterlite-dashboard-browser", "gamma"].map(str::to_owned);
    for (edit, expected) in [
        (
            "[workspace.dependencies]\nalpha = { path = \"alpha\" }\n",
            Vec::new(),
        ),
        ("[profile.dev]\ndebug = 0\n", everything.to_vec()),
    ] {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let base = workspace(root);
        let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        fs::write(root.join("Cargo.toml"), format!("{manifest}\n{edit}")).unwrap();
        commit(root);
        let graph = package_graph(root).unwrap();
        let mut edited = packages(root, &base, &graph, true).unwrap();
        edited.sort_unstable();
        assert_eq!(edited, expected, "{edit}");
    }
}

#[test]
fn a_file_no_package_owns_marks_every_package_only_in_the_full_set() {
    let everything = ["alpha", "beta", "betterlite-dashboard-browser", "gamma"].map(str::to_owned);
    for (file, text, edited_expected) in [
        ("ui/vscode-extension/package.json", "{}\n", Vec::new()),
        (
            ".cargo/config.toml",
            "[net]\nretry = 3\n",
            everything.to_vec(),
        ),
    ] {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let base = workspace(root);
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        commit(root);
        let graph = package_graph(root).unwrap();
        let mut full = packages(root, &base, &graph, false).unwrap();
        full.sort_unstable();
        let mut edited = packages(root, &base, &graph, true).unwrap();
        edited.sort_unstable();
        assert_eq!(full, everything.to_vec(), "{file}");
        assert_eq!(edited, edited_expected, "{file}");
    }
}
