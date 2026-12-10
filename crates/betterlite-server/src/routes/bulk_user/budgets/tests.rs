#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::Member;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::bulk_user_write::contracts::{MembershipData, RosterData};
use betterlite_server_management::bulk_user_write::error::BulkWriteError;
use betterlite_server_management::bulk_user_write::ports::{
    BudgetRow, MemberBudgetResolver as _, NewMemberBudget, RosterTransaction,
};
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::ports::BudgetTable as _;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{Budgets, Table};

#[derive(Default)]
struct Roster(Mutex<Vec<BTreeMap<String, JsonData>>>);

#[async_trait]
impl RosterTransaction for Roster {
    async fn lock_team(&self, _team: &str) -> Result<(), BulkWriteError> {
        Ok(())
    }
    async fn locked_roster(&self, _team: &str) -> Result<Option<Vec<Member>>, BulkWriteError> {
        Ok(None)
    }
    async fn find_budget(&self, budget_id: &str) -> Result<Option<BudgetRow>, BulkWriteError> {
        Ok((budget_id == "shared").then(|| BudgetRow {
            budget_id: budget_id.to_owned(),
        }))
    }
    async fn create_budget(
        &self,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BulkWriteError> {
        self.0.lock().unwrap().push(data.clone());
        Ok(BudgetRow {
            budget_id: "private".to_owned(),
        })
    }
    async fn insert_memberships(&self, _rows: &[MembershipData]) -> Result<(), BulkWriteError> {
        Ok(())
    }
    async fn rewrite_roster(
        &self,
        _team: &str,
        _roster: &RosterData,
    ) -> Result<(), BulkWriteError> {
        Ok(())
    }
}

#[rstest]
#[case::private(Some(Amount(Decimal::ZERO)), "private")]
#[case::shared(None, "shared")]
#[tokio::test]
async fn member_budget_adapters(#[case] max: Option<Amount>, #[case] expected: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let timezone = TimeZoneDatabase::from_env();
    let resolver = Budgets {
        actor: "caller".to_owned(),
        clock: BudgetResetClock {
            now: Utc::now(),
            settings: &config.sections.budget_reset,
            database: &timezone,
        },
    };
    let roster = Roster::default();
    let request = NewMemberBudget {
        max_budget_in_team: max,
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: Some("shared"),
    };
    assert_eq!(
        resolver
            .resolve(&roster, &request)
            .await
            .unwrap()
            .as_deref(),
        Some(expected)
    );
    verify_budget_writes(&roster, max);
}

fn verify_budget_writes(roster: &Roster, max: Option<Amount>) {
    let written = roster.0.lock().unwrap();
    if max.is_some() {
        let fields = written.first().unwrap();
        assert_eq!(
            fields.get("created_by"),
            Some(&JsonData::String("caller".to_owned()))
        );
        assert_eq!(
            fields.get("max_budget"),
            Some(&serde_json::from_str::<JsonData>("0.0").unwrap())
        );
    } else {
        assert!(written.is_empty());
    }
    drop(written);
}

#[tokio::test]
async fn shared_budget_records() {
    let roster = Roster::default();
    let table = Table(&roster);
    assert_eq!(
        table
            .find_unique("shared")
            .await
            .unwrap()
            .unwrap()
            .budget_id,
        "shared"
    );
    assert!(table.find_unique("missing").await.unwrap().is_none());
    assert!(table.update("shared", BTreeMap::new()).await.is_err());
}
