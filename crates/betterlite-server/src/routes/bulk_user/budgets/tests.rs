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
    async fn find_budget(&self, id: &str) -> Result<Option<BudgetRow>, BulkWriteError> {
        Ok((id == "shared").then(|| BudgetRow {
            budget_id: id.to_owned(),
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

#[tokio::test]
async fn member_budget_adapters() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let timezone = TimeZoneDatabase::from_env();
    let resolver = Budgets {
        actor: "caller",
        clock: BudgetResetClock {
            now: Utc::now(),
            settings: &config.sections.budget_reset,
            database: &timezone,
        },
    };
    let roster = Roster::default();
    verify_private(&resolver, &roster).await;
    verify_shared(&resolver, &roster).await;
}

async fn verify_private(resolver: &Budgets<'_>, roster: &Roster) {
    let request = NewMemberBudget {
        max_budget_in_team: Some(Amount(Decimal::ZERO)),
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: Some("shared"),
    };
    assert_eq!(
        resolver.resolve(roster, &request).await.unwrap().as_deref(),
        Some("private")
    );
    let written = roster.0.lock().unwrap().clone();
    let fields = written.first().unwrap();
    assert_eq!(
        fields.get("created_by"),
        Some(&JsonData::String("caller".to_owned()))
    );
    assert_eq!(
        fields.get("max_budget"),
        Some(&serde_json::from_str::<JsonData>("0.0").unwrap())
    );
}

async fn verify_shared(resolver: &Budgets<'_>, roster: &Roster) {
    let shared = NewMemberBudget {
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: Some("shared"),
    };
    assert_eq!(
        resolver.resolve(roster, &shared).await.unwrap().as_deref(),
        Some("shared")
    );
    let table = Table(roster);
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
