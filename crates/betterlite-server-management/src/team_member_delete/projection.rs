use betterlite_db::team_rows::member::Member;

// TeamMemberDeleteRequest's two identity fields, the only part _is_member_addressed_by reads
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberAddress {
    pub user_id: Option<String>,
    pub user_email: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberCleanup {
    pub removed: Vec<Member>,
    pub kept: Vec<Member>,
}

// _is_member_addressed_by: either field matches on its own, and a null on either side never matches
#[must_use]
pub fn is_member_addressed_by(member: &Member, address: &MemberAddress) -> bool {
    let by_id = address.user_id.is_some()
        && member.base.user_id.is_some()
        && address.user_id == member.base.user_id;
    let by_email = address.user_email.is_some()
        && member.base.user_email.is_some()
        && address.user_email == member.base.user_email;
    by_id || by_email
}

// _cleanup_members_with_roles: both lists keep the roster's order
#[must_use]
pub fn cleanup_members_with_roles(members: &[Member], address: &MemberAddress) -> MemberCleanup {
    let mut cleanup = MemberCleanup {
        removed: Vec::new(),
        kept: Vec::new(),
    };
    for member in members {
        if is_member_addressed_by(member, address) {
            cleanup.removed.push(member.clone());
        } else {
            cleanup.kept.push(member.clone());
        }
    }
    cleanup
}
