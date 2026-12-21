#![cfg(test)]

mod completion_ports {
    mod api_base {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use betterlite_config::loader::ConfigLoader;
        use betterlite_logging::outage_alerts::ports::OutageApiBase as _;
        use betterlite_models::catalog::ModelCatalog;
        use betterlite_router::deployment_catalog::scope::litellm_model;
        use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;
        use betterlite_sdk::router_completion::ports::ApiBaseLookup as _;
        use betterlite_server::app::callbacks::alerting::outage::router::RouterOutagePorts;
        use betterlite_server::proxy_router::handle::RouterHandle;
        use betterlite_server::router_views::RouterViews;
        use rstest::rstest;

        const CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://east.example/v1
    model_info:
      id: east
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://west.example/v1
    model_info:
      id: west
";

        #[rstest]
        #[case::east("east", "https://east.example/v1")]
        #[case::west("west", "https://west.example/v1")]
        fn outages_match_completion_base(#[case] id: &str, #[case] expected: &str) {
            let config = ConfigLoader {
                lookup: BTreeMap::<String, String>::new(),
            }
            .load(CONFIG)
            .unwrap();
            let views = RouterViews {
                handle: Arc::new(RouterHandle::default()),
            };
            assert!(views.handle.install_from_config(&config, false).unwrap());
            let router = views.handle.get().unwrap();
            let snapshot = router.catalog_snapshot();
            let queries = router.catalog_queries(&snapshot);
            let deployment = queries.lookup.get_deployment(id).unwrap().unwrap();
            let model = litellm_model(deployment);
            let base = RuntimeApiBase::bundled().api_base(model, &deployment.litellm_params);
            assert_eq!(base.as_deref(), Some(expected));
            let outage = RouterOutagePorts {
                view: views.current(),
                catalog: Arc::new(ModelCatalog::default()),
            };
            assert_eq!(outage.api_base(model, id).unwrap(), base);
        }
    }
}
