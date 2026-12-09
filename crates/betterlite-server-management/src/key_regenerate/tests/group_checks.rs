use betterlite_db::budget_permission_rows::JsonData;

use super::{World, body, caller, http, row, text};

// enforce_member_can_assign_access_groups: a personal key has no team, so a non-admin caller is
// refused before the MCP, search-tool and vector-store grants run
#[tokio::test]
async fn personal_key_groups_denied() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut data = body(&[("access_group_ids", JsonData::Array(vec![text("group-1")]))]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), Some("hash"))
        .await
        .err()
        .expect("a non-admin cannot assign access groups to a personal key");
    assert_eq!(
        http(&error),
        (
            403,
            String::from(
                "a non-admin caller can't assign access groups to a personal key; denied groups: [\"group-1\"]"
            )
        )
    );
    assert!(world.state().grants.is_empty());
}
