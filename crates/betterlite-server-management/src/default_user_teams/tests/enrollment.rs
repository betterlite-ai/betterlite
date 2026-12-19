use std::fs;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::DefaultTeamEnrollment as _;
use betterlite_config::sections::default_user_teams::DefaultTeam;
use betterlite_db::team_rows::member::MemberRole;
use futures_util::future::{Either, select};
use rstest::rstest;
use rust_decimal::Decimal;
use tempfile::NamedTempFile;
use tokio::sync::{Notify, mpsc};
use tracing::subscriber::set_default;

use crate::default_user_teams::enrollment::{ConfiguredDefaultTeams, add_new_user_to_default_team};
use crate::default_user_teams::tests::support::{self, RecordingAdder};
use crate::user_fields::membership::{TeamAddCall, TeamAddError, TeamMemberAdder};

// B736 passes the original user_id, user_email and its proxy_admin auth straight through to B790's adder
#[tokio::test]
async fn enrollment_forwards_email_and_auth() {
    let recorder = Arc::new(RecordingAdder::default());
    let auth = support::auth(&[("user_id", "enrolling-admin"), ("user_role", "proxy_admin")]);
    let string_settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-string\n",
    );
    let string_adder = Arc::clone(&recorder);
    let string_port = ConfiguredDefaultTeams {
        settings: string_settings,
        adder: string_adder,
    };
    string_port
        .enroll("user-1", Some("user-1@example.com"), &auth)
        .await
        .unwrap();
    let record_settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: team-record\n        user_role: admin\n        max_budget_in_team: 0\n",
    );
    let record_adder = Arc::clone(&recorder);
    let record_port = ConfiguredDefaultTeams {
        settings: record_settings,
        adder: record_adder,
    };
    record_port
        .enroll("user-1", Some("user-1@example.com"), &auth)
        .await
        .unwrap();
    let calls = recorder.recorded();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].team_id, "team-string");
    assert_eq!(calls[0].user_id.as_deref(), Some("user-1"));
    assert_eq!(calls[0].user_email.as_deref(), Some("user-1@example.com"));
    assert_eq!(calls[0].role, MemberRole::User);
    assert_eq!(calls[0].max_budget_in_team, None);
    assert_eq!(calls[0].caller_user_id.as_deref(), Some("enrolling-admin"));
    assert_eq!(calls[0].caller_user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(calls[1].team_id, "team-record");
    assert_eq!(calls[1].role, MemberRole::Admin);
    assert_eq!(calls[1].max_budget_in_team, Some(Decimal::ZERO));
}

// check_if_default_team_set turns a mixed list into None, so add_new_user_to_default_team never gathers a record
#[tokio::test]
async fn invalid_team_prevents_gather() {
    let settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-alpha\n      - team_id: null\n",
    );
    assert_eq!(settings.teams.check(), None);
    let recorder = Arc::new(RecordingAdder::default());
    let adder = Arc::clone(&recorder);
    let port = ConfiguredDefaultTeams { settings, adder };
    port.enroll("user-1", None, &support::proxy_admin())
        .await
        .unwrap();
    assert!(recorder.recorded().is_empty());
}

struct GatedAdder {
    calls: Mutex<Vec<String>>,
    entered: mpsc::Sender<String>,
    release: Notify,
}

#[async_trait]
impl TeamMemberAdder for GatedAdder {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let team_id = call.request.team_id.clone();
        self.calls.lock().unwrap().push(team_id.clone());
        if team_id == "team-slow" {
            self.entered.send(team_id).await.unwrap();
            self.release.notified().await;
        }
        Ok(())
    }
}

// gather waits for every team: a slow call that has not finished keeps the enrollment open
#[tokio::test]
async fn enrollment_waits_for_all() {
    let (entered, mut started) = mpsc::channel(4);
    let recorder = Arc::new(GatedAdder {
        calls: Mutex::new(Vec::new()),
        entered,
        release: Notify::new(),
    });
    let settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-fast\n      - team-slow\n",
    );
    let adder = Arc::clone(&recorder);
    let port = ConfiguredDefaultTeams { settings, adder };
    let auth = support::proxy_admin();
    let pending = Box::pin(port.enroll("user-1", None, &auth));
    let next_started = Box::pin(started.recv());
    let Either::Right((team, enrollment)) = select(pending, next_started).await else {
        panic!("enrollment finished before team-slow was released");
    };
    assert_eq!(team, Some("team-slow".to_owned()));
    recorder.release.notify_one();
    enrollment.await.unwrap();
    assert_eq!(
        recorder.calls.lock().unwrap().as_slice(),
        ["team-fast".to_owned(), "team-slow".to_owned()]
    );
}

// return_exceptions=True discards one team's failure while the teams that succeeded keep their writes
#[tokio::test]
async fn enrollment_partial_failure_retains_success() {
    let recorder = Arc::new(RecordingAdder {
        failure_team: Some("team-broken".to_owned()),
        calls: Mutex::new(Vec::new()),
    });
    let settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-broken\n      - team-good\n",
    );
    let adder = Arc::clone(&recorder);
    let port = ConfiguredDefaultTeams { settings, adder };
    port.enroll("user-1", None, &support::proxy_admin())
        .await
        .unwrap();
    let calls = recorder.recorded();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].team_id, "team-broken");
    assert_eq!(calls[1].team_id, "team-good");
}

// B790 owns the duplicate/missing-team debug and the error log for other failures; this layer adds none
#[tokio::test]
async fn enrollment_does_not_add_failure_logging() {
    let adder = Arc::new(RecordingAdder {
        failure_team: Some("team-broken".to_owned()),
        calls: Mutex::new(Vec::new()),
    });
    let settings = support::load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-broken\n      - team-good\n",
    );
    let port = ConfiguredDefaultTeams { settings, adder };
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    port.enroll("user-1", None, &support::proxy_admin())
        .await
        .unwrap();
    drop(guard);
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(output.is_empty(), "{output}");
}

// the source's `if default_teams:` skips no teams, a null teams value, and an empty list, string or mapping
#[rstest]
#[case::no_defaults("litellm_settings: {}\n")]
#[case::null("litellm_settings:\n  default_internal_user_params:\n    teams: null\n")]
#[case::empty_list("litellm_settings:\n  default_internal_user_params:\n    teams: []\n")]
#[case::empty_string("litellm_settings:\n  default_internal_user_params:\n    teams: \"\"\n")]
#[case::empty_mapping("litellm_settings:\n  default_internal_user_params:\n    teams: {}\n")]
#[tokio::test]
async fn port_skips_enrollment_without_default_teams(#[case] source: &str) {
    let recorder = Arc::new(RecordingAdder::default());
    let adder = Arc::clone(&recorder);
    let port = ConfiguredDefaultTeams {
        settings: support::load(source),
        adder,
    };
    port.enroll("user-1", None, &support::proxy_admin())
        .await
        .unwrap();
    assert!(
        recorder.recorded().is_empty(),
        "the enrichment must be skipped"
    );
}

// the gather helper takes the whole list and waits for all of it even when the caller called it directly
#[tokio::test]
async fn add_waits_for_every_supplied_team() {
    let adder = RecordingAdder::default();
    let teams = [
        DefaultTeam::Id("team-one".to_owned()),
        DefaultTeam::Id("team-two".to_owned()),
    ];
    add_new_user_to_default_team(&adder, "user-1", None, &support::proxy_admin(), &teams).await;
    assert_eq!(adder.recorded().len(), 2);
}
