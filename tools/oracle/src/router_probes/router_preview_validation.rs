use crate::router_probes::{ProbeOutput, error::OperationError, random::InjectedRandom};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::router_preview_validation::{
    Availability, Request, Verdict, authorize, availability,
    error::Error,
    fixtures::{Teams, catalog},
    parse, validate,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::runtime::Builder;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    body: String,
    user: Option<String>,
    #[serde(default)]
    pad: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Output {
    status: u16,
    verdict: Option<Verdict>,
    view: Option<Box<Availability>>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let mut output = Output {
        status: 200,
        verdict: None,
        view: None,
    };
    let invalid = |message| OperationError::InvalidRequest { message };
    match (input.parse(), &input.user) {
        (Err(error), _) => output.status = error.rejection().status.as_u16(),
        (Ok(request), None) => {
            let Some(config) = request.complexity_router_config else {
                return Err(invalid("missing config".to_owned()));
            };
            output.verdict = Some(validate(config));
        }
        (Ok(request), Some(_)) => {
            let actor = TeamCaller {
                user_id: input.user.clone(),
                user_role: Some(UserRole::InternalUser),
                team_id: Some("t".to_owned()),
                team_service_account: false,
            };
            let rows = catalog(r#"{"code_keywords":["custom"]}"#)
                .map_err(|error| invalid(error.to_string()))?;
            let runtime = Builder::new_current_thread()
                .build()
                .map_err(|error| invalid(error.to_string()))?;
            let grant =
                runtime.block_on(authorize(&actor, request.team_id.as_deref(), Some(&Teams)));
            let baseline = JsonData::Object(BTreeMap::new());
            match grant.and_then(|scope| {
                availability(&actor, &scope, &request, rows.as_deref(), Some(&baseline))
            }) {
                Ok(view) => output.view = Some(Box::new(view)),
                Err(error) => output.status = error.rejection().status.as_u16(),
            }
        }
    }
    Ok(ProbeOutput::RouterPreviewValidation(output))
}

impl Input {
    fn parse(&self) -> Result<Request, Error> {
        if !self.pad {
            return parse(self.body.as_bytes());
        }
        let mut bytes = self.body.as_bytes().to_vec();
        bytes.resize(0x0010_0001, b' ');
        parse(&bytes)
    }
}
