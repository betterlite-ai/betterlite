#![cfg(test)]

mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use betterlite_auth::agent_access::error::AgentAccessError;
    use betterlite_auth::agent_access_groups::access::AgentAccess;
    use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_db::budget_permission_rows::JsonData;
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;
    use betterlite_server_management::model_info_v2::overlay::{
        ConfigOverlayPort, ConfigOverlayPortError,
    };
    use betterlite_server_management::model_info_v2::pipeline::{
        Effects, InfoFilters, Page, PageCall, Query, Request, SearchCall, list,
    };
    use betterlite_server_mcp::agent_endpoints::agent_models::{json_row, model_info, model_rows};
    use betterlite_server_mcp::agent_endpoints::agent_reads::access::{
        AgentAccessPolicy, AgentRegistryAccess,
    };

    enum AccessMode {
        Restricted(BTreeSet<String>),
        Failure,
    }

    struct FakeAccess {
        mode: AccessMode,
    }

    #[async_trait]
    impl AgentAccessPolicy for FakeAccess {
        async fn accessible(
            &self,
            _auth: &UserAPIKeyAuth,
        ) -> Result<Vec<PolicyAgent>, AgentAccessError> {
            Ok(Vec::new())
        }

        async fn allowed(
            &self,
            _agent_id: &str,
            _auth: &UserAPIKeyAuth,
        ) -> Result<bool, AgentAccessError> {
            Ok(false)
        }

        async fn resolved(&self, _auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
            match &self.mode {
                AccessMode::Restricted(ids) => Ok(AgentAccess::Restricted(ids.clone())),
                AccessMode::Failure => Err(AgentAccessError::Rejected {
                    status: 500,
                    detail: String::from("the resolver failed"),
                }),
            }
        }
    }

    struct FakeRegistry {
        agents: BTreeMap<String, PolicyAgent>,
    }

    impl AgentRegistryAccess for FakeRegistry {
        fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
            BTreeSet::from([String::from(agent_id)])
        }

        fn get_agent_by_id(&self, agent_id: &str) -> Option<PolicyAgent> {
            self.agents.get(agent_id).cloned()
        }
    }

    fn planner() -> PolicyAgent {
        serde_json::from_str(
            r#"{"agent_id":"agent-1","agent_name":"planner","agent_card_params":{}}"#,
        )
        .unwrap()
    }

    fn caller() -> UserAPIKeyAuth {
        UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::<String, JsonData>::new())).unwrap()
    }

    fn row(name: &str) -> JsonObject {
        let mut info = JsonObject::new();
        info.insert(String::from("id"), Json::Text(format!("id-{name}")));
        let mut params = JsonObject::new();
        params.insert(
            String::from("model"),
            Json::Text(String::from("openai/gpt-4o")),
        );
        let mut listed = JsonObject::new();
        listed.insert(String::from("model_name"), Json::Text(String::from(name)));
        listed.insert(String::from("litellm_params"), Json::Object(params));
        listed.insert(String::from("model_info"), Json::Object(info));
        listed
    }

    fn name_of_row(row: &JsonObject) -> String {
        let Some(Json::Text(name)) = row.get("model_name") else {
            return String::new();
        };
        name.clone()
    }

    fn joined(models: &[JsonObject]) -> String {
        models.iter().map(name_of_row).collect::<Vec<_>>().join(",")
    }

    fn fields_of(row: &Json) -> &JsonObject {
        let Json::Object(fields) = row else {
            panic!("row object");
        };
        fields
    }

    fn names(body: &JsonObject) -> Vec<String> {
        let Some(Json::List(rows)) = body.get("data") else {
            panic!("data list");
        };
        rows.iter().map(fields_of).map(name_of_row).collect()
    }

    fn number(body: &JsonObject, key: &str) -> i64 {
        let Some(Json::Number(value)) = body.get(key) else {
            panic!("{key} number");
        };
        value.as_i64().unwrap_or_default()
    }

    fn slice(models: Vec<JsonObject>, call: &PageCall<'_>) -> Page {
        let take = usize::try_from(call.size).unwrap_or(0);
        let data = models.into_iter().take(take).collect();
        Page {
            data,
            total_count: call.total_count,
            current_page: call.page,
            total_pages: 1,
            size: call.size,
        }
    }

    fn base_query() -> Query {
        Query::default()
    }

    struct FakeEffects {
        access: FakeAccess,
        registry: FakeRegistry,
        trace: Mutex<Vec<String>>,
    }

    impl FakeEffects {
        fn new(mode: AccessMode) -> Self {
            Self {
                access: FakeAccess { mode },
                registry: FakeRegistry {
                    agents: BTreeMap::from([(String::from("agent-1"), planner())]),
                },
                trace: Mutex::new(Vec::new()),
            }
        }

        fn record(&self, entry: String) {
            self.trace.lock().unwrap().push(entry);
        }

        fn calls(&self) -> Vec<String> {
            self.trace.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Effects for FakeEffects {
        fn database_connected(&self) -> bool {
            true
        }

        async fn by_id(
            &self,
            _model_id: &str,
            _search: Option<&str>,
        ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
            Ok(Vec::new())
        }

        async fn search(
            &self,
            models: Vec<JsonObject>,
            _caller: &UserAPIKeyAuth,
            _call: &SearchCall<'_>,
        ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
            Ok(models)
        }

        async fn user_models_only(
            &self,
            models: Vec<JsonObject>,
            _caller: &UserAPIKeyAuth,
        ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
            Ok(models)
        }

        async fn team_and_direct(
            &self,
            models: Vec<JsonObject>,
            _caller: &UserAPIKeyAuth,
        ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
            Ok(models)
        }

        async fn enrich(
            &self,
            model: JsonObject,
            _debug: bool,
        ) -> Result<JsonObject, ModelInfoV2Error> {
            Ok(model)
        }

        async fn filter_by_team(
            &self,
            models: Vec<JsonObject>,
            _team_id: &str,
            _caller: &UserAPIKeyAuth,
        ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
            Ok(models)
        }

        fn sort(
            &self,
            mut models: Vec<JsonObject>,
            _sort_by: &str,
            _sort_order: Option<&str>,
        ) -> Vec<JsonObject> {
            self.record(format!("sort|{}", joined(&models)));
            models.sort_by_key(name_of_row);
            models
        }

        async fn agent_rows(
            &self,
            models: Vec<JsonObject>,
            caller: &UserAPIKeyAuth,
        ) -> Vec<JsonObject> {
            self.record(format!("agents|{}", joined(&models)));
            let infos = model_rows(
                &self.access,
                &self.registry,
                caller,
                "v2/model/info",
                model_info,
            )
            .await;
            models
                .into_iter()
                .chain(infos.into_iter().map(json_row))
                .collect()
        }

        fn info_filters(
            &self,
            models: Vec<JsonObject>,
            _filters: &InfoFilters<'_>,
        ) -> Vec<JsonObject> {
            self.record(format!("filters|{}", joined(&models)));
            models
        }

        fn paginate(&self, models: Vec<JsonObject>, call: &PageCall<'_>) -> Page {
            self.record(format!("paginate|{}", call.total_count));
            slice(models, call)
        }
    }

    struct FixedOverlay;

    #[async_trait]
    impl ConfigOverlayPort for FixedOverlay {
        async fn reload_config(&self) -> Result<(), ConfigOverlayPortError> {
            Ok(())
        }
    }

    async fn listing(effects: &FakeEffects, query: &Query) -> JsonObject {
        let auth = caller();
        let request = Request {
            caller: &auth,
            query,
        };
        let rows = vec![row("b-model"), row("a-model")];
        list(rows, &request, effects, &FixedOverlay).await.unwrap()
    }

    #[tokio::test]
    async fn agent_rows_land_after_the_sort() {
        let effects = FakeEffects::new(AccessMode::Restricted(BTreeSet::from([String::from(
            "agent-1",
        )])));
        let query = Query {
            sort_by: Some(String::from("model_name")),
            ..base_query()
        };
        let body = listing(&effects, &query).await;
        assert_eq!(
            names(&body),
            vec![
                String::from("a-model"),
                String::from("b-model"),
                String::from("a2a/planner"),
            ]
        );
        assert_eq!(number(&body, "total_count"), 3);
        assert_eq!(
            effects.calls(),
            vec![
                String::from("sort|b-model,a-model"),
                String::from("agents|a-model,b-model"),
                String::from("filters|a-model,b-model,a2a/planner"),
                String::from("paginate|3"),
            ]
        );
    }

    #[tokio::test]
    async fn agent_append_failure_preserves_rows() {
        let effects = FakeEffects::new(AccessMode::Failure);
        let query = Query {
            sort_by: Some(String::from("model_name")),
            ..base_query()
        };
        let body = listing(&effects, &query).await;
        assert_eq!(
            names(&body),
            vec![String::from("a-model"), String::from("b-model")]
        );
        assert_eq!(number(&body, "total_count"), 2);
        assert_eq!(
            effects.calls(),
            vec![
                String::from("sort|b-model,a-model"),
                String::from("agents|a-model,b-model"),
                String::from("filters|a-model,b-model"),
                String::from("paginate|2"),
            ]
        );
    }
}
