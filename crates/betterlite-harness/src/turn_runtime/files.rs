use std::collections::{BTreeMap, BTreeSet};

use crate::errors::HarnessError;
use crate::events::{Event, FileChange};
use crate::sandbox::Sandbox;
use crate::snapshots::build_file_changes;
use crate::types::FileChangeKind;

pub(super) const fn kind_name(kind: FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Created => "created",
        FileChangeKind::Modified => "modified",
        FileChangeKind::Deleted => "deleted",
    }
}

pub(super) async fn merge_file_changes<S>(
    sandbox: &S,
    before: &BTreeMap<String, String>,
    before_contents: &BTreeMap<String, Vec<u8>>,
    events: &[Event],
) -> Result<Vec<FileChange>, HarnessError>
where
    S: Sandbox,
{
    let after = sandbox.snapshot().await?;
    let mut files = build_file_changes(sandbox, before, &after, before_contents).await;
    let mut seen = files
        .iter()
        .map(|change| change.path.clone())
        .collect::<BTreeSet<_>>();
    for event in events {
        if let Event::FileChange(change) = event
            && seen.insert(change.path.clone())
        {
            files.push(change.clone());
        }
    }
    Ok(files)
}

pub(super) fn yielded_changes(
    files: &[FileChange],
    emitted_files: &BTreeSet<(String, &'static str)>,
    events: &mut Vec<Event>,
) -> Vec<FileChange> {
    let mut yielded = Vec::new();
    for change in files {
        if !emitted_files.contains(&(change.path.clone(), kind_name(change.kind))) {
            events.push(Event::FileChange(change.clone()));
            yielded.push(change.clone());
        }
    }
    yielded
}
