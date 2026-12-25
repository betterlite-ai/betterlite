use rstest::rstest;
use serde_json::Value;

use super::{
    HISTORY_PATH, HISTORY_WINDOW, INSIGHTS_PATH, TASKS_PATH, WINDOW, compared, seeded_peers,
};
use crate::model_insights_http::peers::{MASTER_KEY, MEMBER_KEY, VIEWER_KEY};

const INSIGHTS_ROLE: &str = "Only proxy admins can view deployment-wide model insights";
const HISTORY_ROLE: &str = "Only proxy admin roles can view prompt caching requests";
const CURSOR_PAIR: &str = "cursor_start_time and cursor_request_id must be provided together";
const REVERSED: &str = "end_date must not be earlier than start_date";

#[derive(Clone, Copy)]
enum Expected {
    // the same answer the master key gets
    MasterView,
    // a handler's HTTPException, which proves the caller's key passed authentication
    Refused(u16, &'static str),
    // FastAPI's own validation answer, before the handler runs
    Framework(u16),
}

#[rstest]
#[case::insights_viewer(INSIGHTS_PATH, WINDOW, VIEWER_KEY, Expected::MasterView)]
#[case::tasks_viewer(TASKS_PATH, WINDOW, VIEWER_KEY, Expected::MasterView)]
#[case::history_viewer(HISTORY_PATH, HISTORY_WINDOW, VIEWER_KEY, Expected::MasterView)]
#[case::insights_member(
    INSIGHTS_PATH,
    WINDOW,
    MEMBER_KEY,
    Expected::Refused(403, INSIGHTS_ROLE)
)]
#[case::tasks_member(TASKS_PATH, WINDOW, MEMBER_KEY, Expected::Refused(403, INSIGHTS_ROLE))]
#[case::history_member(
    HISTORY_PATH,
    HISTORY_WINDOW,
    MEMBER_KEY,
    Expected::Refused(403, HISTORY_ROLE)
)]
#[case::history_unpaired_cursor(
    HISTORY_PATH,
    "start_date=2026-01-10T00:00:00Z&end_date=2026-01-11T00:00:00Z&cursor_start_time=2026-01-10T18:00:00Z",
    MASTER_KEY,
    Expected::Refused(400, CURSOR_PAIR)
)]
#[case::history_reversed_window(
    HISTORY_PATH,
    "start_date=2026-01-11T00:00:00Z&end_date=2026-01-10T00:00:00Z",
    MASTER_KEY,
    Expected::Refused(400, REVERSED)
)]
#[case::history_role_before_cursor(
    HISTORY_PATH,
    "start_date=2026-01-10T00:00:00Z&end_date=2026-01-11T00:00:00Z&cursor_request_id=hist-tie-c",
    MEMBER_KEY,
    Expected::Refused(403, HISTORY_ROLE)
)]
#[case::insights_invalid_metric(
    INSIGHTS_PATH,
    "start_date=2026-01-10&end_date=2026-01-11&metric=latency",
    MASTER_KEY,
    Expected::Framework(422)
)]
#[case::insights_role_before_dates(
    INSIGHTS_PATH,
    "start_date=yesterday&end_date=today",
    MEMBER_KEY,
    Expected::Refused(403, INSIGHTS_ROLE)
)]
fn access_order_http(
    #[case] path: &str,
    #[case] query: &str,
    #[case] key: &str,
    #[case] expected: Expected,
) {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let target = format!("{path}?{query}");
    let label = format!("access{}-{query}", path.replace('/', "-"));
    let caller = compared(&peers, &target, key, &label);
    let master = compared(&peers, &target, MASTER_KEY, &format!("{label}-master"));
    peers.close().unwrap();
    let answered = &caller.litellm;
    match expected {
        Expected::MasterView => {
            assert_eq!(answered.status, 200);
            assert_eq!(answered.body, master.litellm.body);
            assert_eq!(caller.betterlite.body, master.betterlite.body);
        }
        Expected::Refused(status, detail) => {
            let refusal = (answered.status, &answered.body["detail"]);
            assert_eq!(refusal, (status, &Value::from(detail)));
        }
        Expected::Framework(status) => assert_eq!(answered.status, status),
    }
}
