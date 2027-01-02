#![cfg(test)]

use std::fs;

use super::git;

#[test]
fn a_failure_that_prints_only_to_stdout_keeps_the_output_and_the_status() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    fs::write(root.join("probe.txt"), "one\n").unwrap();
    git(root, &["init", "-q"]).unwrap();
    git(root, &["add", "probe.txt"]).unwrap();
    fs::write(root.join("probe.txt"), "two\n").unwrap();
    let failure = git(root, &["diff", "--exit-code", "--", "probe.txt"])
        .unwrap_err()
        .to_string();
    assert!(
        failure.starts_with("git diff --exit-code -- probe.txt failed (exit status: 1): "),
        "{failure}"
    );
    assert!(failure.contains("+two"), "{failure}");
}
