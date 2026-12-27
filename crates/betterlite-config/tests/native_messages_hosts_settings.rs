#![cfg(test)]

mod native_messages_hosts {
    use std::collections::BTreeMap;

    use betterlite_config::loader::ConfigLoader;
    use betterlite_config::sections::native_messages_hosts_settings::Settings;
    use rstest::rstest;
    use secrecy::ExposeSecret;

    fn load(source: &str, environment: &[(&str, &str)]) -> Settings {
        let lookup = environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>();
        ConfigLoader { lookup }
            .load(source)
            .expect("the config loads")
            .sections
            .native_messages_hosts_settings
    }

    #[rstest]
    #[case::module_key("litellm_settings:\n  api_key: global-key\n", &[], Some("global-key"))]
    #[case::environment_reference("litellm_settings:\n  api_key: os.environ/SHARED_KEY\n", &[("SHARED_KEY", "referenced-key")], Some("referenced-key"))]
    #[case::absent("", &[], None)]
    fn load_the_global_key(
        #[case] source: &str,
        #[case] environment: &[(&str, &str)],
        #[case] expected: Option<&str>,
    ) {
        let settings = load(source, environment);
        assert_eq!(
            settings
                .global_api_key
                .as_ref()
                .map(ExposeSecret::expose_secret),
            expected
        );
    }
}
