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
    use betterlite_router::model_group_info::group::ModelGroupInfo;
    use betterlite_server_management::model_listing::available::AvailableModelsRequest;
    use betterlite_server_management::model_management::error::DependencyError;
    use betterlite_server_management::model_management::group_info::{
        GroupInfoRequest, ModelGroupInfoProxy, model_group_info,
    };
    use betterlite_server_management::model_management::ports::{CatalogRequest, GroupInfoPorts};
    use betterlite_server_mcp::agent_endpoints::agent_models::{group_for, group_row, model_rows};
    use betterlite_server_mcp::agent_endpoints::agent_reads::access::{
        AgentAccessPolicy, AgentRegistryAccess,
    };

    struct ScriptedPorts {
        names: Vec<String>,
        hidden_calls: Mutex<Vec<Vec<String>>>,
    }

    impl ScriptedPorts {
        fn with_names(names: &[&str]) -> Self {
            Self {
                names: names.iter().map(|name| String::from(*name)).collect(),
                hidden_calls: Mutex::new(Vec::new()),
            }
        }

        fn hidden_calls(&self) -> Vec<Vec<String>> {
            self.hidden_calls.lock().unwrap().clone()
        }

        fn record_hidden(&self, public_names: &[String]) -> BTreeSet<String> {
            self.hidden_calls
                .lock()
                .unwrap()
                .push(public_names.to_vec());
            BTreeSet::new()
        }
    }

    #[async_trait]
    impl GroupInfoPorts for ScriptedPorts {
        fn public_model_groups(&self) -> Option<Vec<String>> {
            None
        }

        fn internal_to_public(&self) -> BTreeMap<String, String> {
            BTreeMap::new()
        }

        fn router_model_names(&self) -> Result<Vec<String>, DependencyError> {
            Ok(Vec::new())
        }

        async fn complete_catalog(
            &self,
            _request: &CatalogRequest<'_>,
        ) -> Result<Vec<String>, DependencyError> {
            Ok(Vec::new())
        }

        async fn available_models(
            &self,
            _auth: &UserAPIKeyAuth,
            _request: &AvailableModelsRequest<'_>,
        ) -> Result<Vec<String>, DependencyError> {
            Ok(self.names.clone())
        }

        async fn undiscoverable(
            &self,
            _names: &[String],
            _auth: &UserAPIKeyAuth,
            _team_id: Option<&str>,
        ) -> Result<BTreeSet<String>, DependencyError> {
            Ok(BTreeSet::new())
        }

        async fn model_group_metadata(
            &self,
            _model_group: &str,
        ) -> Result<Option<ModelGroupInfo>, DependencyError> {
            Ok(None)
        }

        async fn hidden_names(
            &self,
            _auth: &UserAPIKeyAuth,
            public_names: &[String],
        ) -> Result<BTreeSet<String>, DependencyError> {
            Ok(self.record_hidden(public_names))
        }
    }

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

    fn caller() -> UserAPIKeyAuth {
        UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::<String, JsonData>::new())).unwrap()
    }

    fn planner() -> PolicyAgent {
        serde_json::from_str(
            r#"{"agent_id":"agent-1","agent_name":"planner","agent_card_params":{}}"#,
        )
        .unwrap()
    }

    async fn agent_rows(restricted: bool) -> Vec<ModelGroupInfoProxy> {
        let mode = if restricted {
            AccessMode::Restricted(BTreeSet::from([String::from("agent-1")]))
        } else {
            AccessMode::Failure
        };
        let access = FakeAccess { mode };
        let registry = FakeRegistry {
            agents: BTreeMap::from([(String::from("agent-1"), planner())]),
        };
        let auth = caller();
        model_rows(&access, &registry, &auth, "model_group/info", group_for)
            .await
            .into_iter()
            .map(group_row)
            .collect()
    }

    fn names(rows: &[ModelGroupInfoProxy]) -> Vec<String> {
        rows.iter().map(|row| row.model_group.clone()).collect()
    }

    const fn request(model_group: Option<&str>) -> GroupInfoRequest<'_> {
        GroupInfoRequest {
            model_group,
            user_model: None,
            infer_model_from_keys: false,
        }
    }

    #[tokio::test]
    async fn agents_appended_after_model_filter() {
        let rows = agent_rows(true).await;
        let ports = ScriptedPorts::with_names(&["gpt-4o", "claude"]);
        let auth = caller();
        let matched = model_group_info(Some(&ports), &auth, &request(Some("gpt-4o")), &rows)
            .await
            .unwrap();
        assert_eq!(
            names(&matched),
            vec![String::from("gpt-4o"), String::from("a2a/planner")]
        );
        let missing_group = model_group_info(Some(&ports), &auth, &request(Some("missing")), &rows)
            .await
            .unwrap();
        assert_eq!(names(&missing_group), vec![String::from("a2a/planner")]);
        assert_eq!(
            ports.hidden_calls(),
            vec![
                vec![String::from("gpt-4o"), String::from("a2a/planner")],
                vec![String::from("a2a/planner")],
            ]
        );
    }

    #[tokio::test]
    async fn agent_failure_retains_rows() {
        let rows = agent_rows(false).await;
        assert!(rows.is_empty());
        let ports = ScriptedPorts::with_names(&["gpt-4o"]);
        let auth = caller();
        let listed = model_group_info(Some(&ports), &auth, &request(None), &rows)
            .await
            .unwrap();
        assert_eq!(names(&listed), vec![String::from("gpt-4o")]);
        assert_eq!(ports.hidden_calls(), vec![vec![String::from("gpt-4o")]]);
    }
}
