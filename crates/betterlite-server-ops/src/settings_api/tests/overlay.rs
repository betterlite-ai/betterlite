use super::super::{
    fixtures::ports::Ports,
    overlay::{CostOverlay, IpOverlay, ReloadOverlay},
};
use crate::{
    config_overlay_port::ConfigOverlayPortError,
    signup_defaults_routes::testing::{Fixture, Observations},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::{
    allowed_ip_routes::overlay as ips, model_info_v2::overlay as model_info,
    sso_settings_routes::state as sso, ui_theme_routes::ports as theme,
};
use betterlite_server_spend::cost_settings_routes::port as cost;
use rstest::rstest;
use std::{
    collections::{BTreeMap, BTreeSet},
    slice,
    sync::{Arc, atomic::Ordering},
};

#[rstest]
#[case::unavailable(
    ConfigOverlayPortError::DatabaseUnavailable,
    (
        sso::ConfigOverlayPortError::DatabaseUnavailable,
        theme::ConfigOverlayPortError::DatabaseUnavailable,
        model_info::ConfigOverlayPortError::DatabaseUnavailable,
    ),
    ips::ConfigOverlayPortError::DatabaseUnavailable,
    cost::ConfigOverlayPortError::DatabaseUnavailable
)]
#[case::reload(
    ConfigOverlayPortError::Reload,
    (
        sso::ConfigOverlayPortError::Reload,
        theme::ConfigOverlayPortError::Reload,
        model_info::ConfigOverlayPortError::Reload,
    ),
    ips::ConfigOverlayPortError::Reload,
    cost::ConfigOverlayPortError::Reload
)]
#[case::pass(
    ConfigOverlayPortError::PassThrough,
    (
        sso::ConfigOverlayPortError::PassThrough,
        theme::ConfigOverlayPortError::PassThrough,
        model_info::ConfigOverlayPortError::PassThrough,
    ),
    ips::ConfigOverlayPortError::PassThrough,
    cost::ConfigOverlayPortError::Reload
)]
#[tokio::test]
async fn overlay_failures(
    #[case] error: ConfigOverlayPortError,
    // SSO, the UI theme and model info all reload through ReloadOverlay, so they share one case argument
    #[case] reload_errors: (
        sso::ConfigOverlayPortError,
        theme::ConfigOverlayPortError,
        model_info::ConfigOverlayPortError,
    ),
    #[case] ip_error: ips::ConfigOverlayPortError,
    #[case] cost_error: cost::ConfigOverlayPortError,
) {
    let (sso_error, theme_error, model_info_error) = reload_errors;
    let fake = Fixture {
        failure: Some(error),
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    };
    let shared = Arc::new(fake);
    let reload = ReloadOverlay(Arc::<Fixture>::clone(&shared));
    assert_eq!(
        sso::ConfigOverlayPort::reload_config(&reload)
            .await
            .unwrap_err(),
        sso_error
    );
    assert_eq!(
        theme::ConfigOverlayPort::reload_config(&reload)
            .await
            .unwrap_err(),
        theme_error
    );
    assert_eq!(
        model_info::ConfigOverlayPort::reload_config(&reload)
            .await
            .unwrap_err(),
        model_info_error
    );
    let ip = IpOverlay {
        reload: Arc::<Fixture>::clone(&shared),
        effects: Arc::new(Ports::default()),
    };
    assert_eq!(
        ips::ConfigOverlayPort::reload_config(&ip)
            .await
            .unwrap_err(),
        ip_error
    );
    let costs = CostOverlay {
        reload: shared,
        effects: Arc::new(Ports::default()),
    };
    assert_eq!(
        cost::ConfigOverlayPort::reload_config(&costs)
            .await
            .unwrap_err(),
        cost_error
    );
}

#[rstest]
#[case::off(false)]
#[case::on(true)]
#[tokio::test]
async fn shared_reload_preserves_values_and_effects(#[case] enabled: bool) {
    let fake = Fixture {
        failure: None,
        config: BTreeMap::from([("sentinel".to_owned(), JsonValue::Bool(true))]),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    };
    let shared = Arc::new(fake);
    let effects = Arc::new(Ports::default());
    effects.database.store(enabled, Ordering::SeqCst);
    effects.enabled.store(enabled, Ordering::SeqCst);
    effects.unpriced.store(enabled, Ordering::SeqCst);
    let costs = CostOverlay {
        reload: Arc::<Fixture>::clone(&shared),
        effects: Arc::<Ports>::clone(&effects),
    };
    assert_eq!(cost::ConfigOverlayPort::database_connected(&costs), enabled);
    assert_eq!(
        cost::ConfigOverlayPort::store_model_in_db(&costs).await,
        enabled
    );
    assert_eq!(cost::ConfigOverlayPort::block_unpriced(&costs), enabled);
    let mut snapshot = cost::ConfigOverlayPort::reload_config(&costs)
        .await
        .unwrap();
    assert_eq!(snapshot.values, shared.config);
    assert_eq!(snapshot.baseline.as_ref(), Some(&shared.config));
    cost::ConfigOverlayPort::save_config(&costs, &mut snapshot)
        .await
        .unwrap();
    assert_eq!(*effects.costs.lock().unwrap(), [snapshot]);
    let update = cost::LitellmSettingUpdate {
        key: "sentinel",
        value: JsonValue::Bool(true),
    };
    cost::ConfigOverlayPort::publish_setting(&costs, update.clone());
    assert_eq!(*effects.published.lock().unwrap(), [update]);
    let ip = IpOverlay {
        reload: Arc::<Fixture>::clone(&shared),
        effects: Arc::<Ports>::clone(&effects),
    };
    assert_eq!(
        ips::ConfigOverlayPort::reload_config(&ip).await.unwrap(),
        shared.config
    );
    ips::ConfigOverlayPort::save_config(&ip, shared.config.clone())
        .await
        .unwrap();
    assert_eq!(
        effects.ips.lock().unwrap().as_slice(),
        slice::from_ref(&shared.config)
    );
    let reload = ReloadOverlay(Arc::<Fixture>::clone(&shared));
    sso::ConfigOverlayPort::reload_config(&reload)
        .await
        .unwrap();
    let theme = theme::ConfigOverlayPort::reload_config(&reload)
        .await
        .unwrap();
    assert_eq!(theme.values, shared.config);
    assert_eq!(theme.baseline.as_ref(), Some(&shared.config));
    assert_eq!(shared.observed.events.lock().unwrap().len(), 4);
}
