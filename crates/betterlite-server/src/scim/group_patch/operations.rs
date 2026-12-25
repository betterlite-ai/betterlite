use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_guardrails::cisco_conversation::json::Json;
use betterlite_server_management::scim_member_identity::resolver::MemberResolver;
use betterlite_server_management::scim_records::MANAGED_TEAM_METADATA_KEY;
use betterlite_server_management::scim_records::group::{Member, MemberKind};
use betterlite_server_management::scim_records::patch::{Patch, PatchOp};
use serde_json::value::RawValue;

use super::Services;
use super::error::PatchError;
use crate::scim_user_patch::{MemberPath, decode_scim_member_path, parse_member_entries};

pub(super) struct Changes {
    pub(super) alias: Option<String>,
    pub(super) metadata: BTreeMap<String, JsonData>,
    pub(super) roster: Roster,
}

pub(super) enum Roster {
    Absolute(BTreeSet<String>),
    Delta {
        add: BTreeSet<String>,
        remove: BTreeSet<String>,
    },
}

impl Roster {
    pub(super) fn target(self, current: &BTreeSet<String>) -> BTreeSet<String> {
        match self {
            Self::Absolute(ids) => ids,
            Self::Delta { add, remove } => {
                let mut retained: BTreeSet<_> = current.difference(&remove).cloned().collect();
                retained.extend(add);
                retained
            }
        }
    }
}

enum Alias {
    Keep,
    Set(String),
    Clear,
}

struct Working {
    alias: Alias,
    metadata: BTreeMap<String, JsonData>,
    members: BTreeSet<String>,
    replaced: bool,
}

impl Changes {
    pub(super) async fn evaluate(
        services: &Services,
        stores: &RoutedStores,
        request: &Patch,
        snapshot: &BTreeSet<String>,
        mut metadata: BTreeMap<String, JsonData>,
    ) -> Result<Self, PatchError> {
        metadata.insert(MANAGED_TEAM_METADATA_KEY.to_owned(), JsonData::Bool(true));
        let mut working = Working {
            alias: Alias::Keep,
            metadata,
            members: snapshot.clone(),
            replaced: false,
        };
        for operation in &request.operations {
            let path = operation.path.as_deref().unwrap_or_default();
            let lower = path.to_lowercase();
            let raw = operation.value.as_deref().map_or("null", RawValue::get);
            let value: JsonData = serde_json::from_str(raw)?;
            if lower.starts_with("members") {
                let entries = member_entries(path, &value)?;
                working
                    .edit_members(services, stores, operation.op, &entries)
                    .await?;
            } else {
                working.attribute(lower, operation.op, value, raw);
            }
        }
        working.finish(snapshot)
    }
}

impl Working {
    fn attribute(&mut self, path: String, op: PatchOp, value: JsonData, raw: &str) {
        match (path.as_str(), op) {
            ("displayname", PatchOp::Remove) => self.alias = Alias::Clear,
            ("displayname", PatchOp::Add | PatchOp::Replace) => {
                self.alias = Alias::Set(Json::parse(raw).python_str());
            }
            ("externalid", PatchOp::Remove) => {
                self.metadata.remove("externalId");
            }
            ("externalid", PatchOp::Add | PatchOp::Replace) => {
                self.metadata.insert(
                    "externalId".to_owned(),
                    JsonData::String(Json::parse(raw).python_str()),
                );
            }
            (_, PatchOp::Remove) => {
                self.metadata.remove(&path);
            }
            (_, PatchOp::Add | PatchOp::Replace) => {
                self.metadata.insert(path, value);
            }
        }
    }

    async fn edit_members(
        &mut self,
        services: &Services,
        stores: &RoutedStores,
        op: PatchOp,
        entries: &[Member],
    ) -> Result<(), PatchError> {
        match op {
            PatchOp::Remove => {
                let drop_ids = MemberResolver {
                    store: stores.writer.as_ref(),
                }
                .member_ids_to_drop(entries, &self.members)
                .await?;
                for id in drop_ids {
                    self.members.remove(&id);
                }
            }
            PatchOp::Add => self
                .members
                .extend(services.admit_members(stores, entries).await?),
            PatchOp::Replace => {
                self.members = services
                    .admit_members(stores, entries)
                    .await?
                    .into_iter()
                    .collect();
                self.replaced = true;
            }
        }
        Ok(())
    }

    fn finish(self, snapshot: &BTreeSet<String>) -> Result<Changes, PatchError> {
        let alias = match self.alias {
            Alias::Keep => None,
            Alias::Set(text) => Some(text),
            Alias::Clear => return Err(PatchError::RequiredName),
        };
        let roster = if self.replaced {
            Roster::Absolute(self.members)
        } else {
            Roster::Delta {
                add: self.members.difference(snapshot).cloned().collect(),
                remove: snapshot.difference(&self.members).cloned().collect(),
            }
        };
        Ok(Changes {
            alias,
            metadata: self.metadata,
            roster,
        })
    }
}

fn member_entries(path: &str, value: &JsonData) -> Result<Vec<Member>, serde_json::Error> {
    if !matches!(value, JsonData::Null) {
        return parse_member_entries(value);
    }
    Ok(
        decode_scim_member_path(path.as_bytes(), MemberPath::Members)
            .into_iter()
            .map(|id| Member {
                value: id,
                display: None,
                kind: MemberKind::default(),
            })
            .collect(),
    )
}
