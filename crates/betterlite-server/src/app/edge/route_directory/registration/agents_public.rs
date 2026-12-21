use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    (
        "GET",
        "/.well-known/agent-skills/index.json",
        "agent_skills_index",
    ),
    (
        "GET",
        "/.well-known/skills/index.json",
        "agent_skills_index",
    ),
    (
        "GET",
        "/v1/skills/{skill_id}/archive",
        "agent_skills_archive",
    ),
];
