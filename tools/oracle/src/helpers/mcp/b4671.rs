use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::{
    fixtures::admitted_subject, scoped_source_auth, source_identity, with_explicit_grants_only,
};
use betterlite_mcp::access::SourceGrant;
use betterlite_mcp::access::attribution::attributing_source;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
mod tests;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    SourceOwn {
        fresh: bool,
        explicit: bool,
    },
    SourceTeam,
    Attribution {
        sources: Vec<GrantInput>,
        server: String,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantInput {
    team_id: Option<String>,
    org_id: Option<String>,
    servers: BTreeSet<String>,
}
#[derive(Deserialize, Serialize)]
struct Permission {
    mcp_servers: Option<Vec<String>>,
}
#[derive(Deserialize, Serialize)]
struct Wire {
    user_id: Option<String>,
    team_id: Option<String>,
    org_id: Option<String>,
    object_permission_id: Option<String>,
    object_permission: Option<Permission>,
    access_group_ids: Option<Vec<String>>,
    api_key: Option<String>,
    token: Option<String>,
    user_role: Option<String>,
    rpm_limit: Option<i64>,
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        match input {
            Input::SourceOwn { fresh, explicit } => source_answer(None, (*fresh, *explicit)),
            Input::SourceTeam => source_answer(Some("team"), (false, false)),
            Input::Attribution { sources, server } => {
                let mut grants = Vec::new();
                for entry in sources {
                    let fields = serde_json::from_str(
                        &json!({"team_id":entry.team_id,"org_id":entry.org_id}).to_string(),
                    )?;
                    grants.push(SourceGrant {
                        source: UserAPIKeyAuth::construct(AuthInput::Dict(fields))
                            .or_value_error()?,
                        servers: entry.servers.clone(),
                    });
                }
                Ok(
                    attributing_source(&grants, server).map_or(json!(null), |grant| {
                        let identity = source_identity(&grant.source);
                        json!({"team_id":identity.team_id,"org_id":identity.org_id})
                    }),
                )
            }
        }
    }
}
fn source_answer(team: Option<&str>, flags: (bool, bool)) -> HelperResult {
    let (fresh, explicit) = flags;
    let fields = serde_json::from_str(
        r#"{"user_id":"human","api_key":"sk-secret","user_role":"proxy_admin","rpm_limit":12,"object_permission_id":"own","object_permission":{"object_permission_id":"own","mcp_servers":["server"]},"access_group_ids":["group"]}"#,
    )?;
    let original = admitted_subject(fields, None, fresh).or_value_error()?;
    let flagged = if explicit {
        with_explicit_grants_only(original)
    } else {
        original
    };
    let scoped = scoped_source_auth(&flagged, team, None, team.is_none());
    let wire: Wire = serde_json::from_str(&serde_json::to_string(&scoped)?)?;
    let identity = source_identity(&scoped);
    Ok(
        json!({"identity":wire,"fresh":identity.requires_fresh_policy,"explicit":identity.mcp_explicit_grants_only,"admitted":key_identity(&scoped).mcp_admitted_user_subject}),
    )
}
