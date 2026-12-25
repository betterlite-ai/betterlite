use rstest::rstest;

use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_selection::SnapshotCell;
use crate::adaptive_selection::StateSnapshot;
use crate::strategy_registration::Release;
use crate::strategy_registration::declarations::Declarations;

use super::{complexity, key, load, register, registration};

const TWO_ROUTERS: &str = "
model_list:
  - model_name: zeta
    litellm_params:
      model: auto_router/adaptive_router
      adaptive_router_config:
        available_models: [small]
  - model_name: alpha
    litellm_params:
      model: auto_router/adaptive_router
      adaptive_router_config:
        available_models: [small, middle]
  - model_name: small
    litellm_params:
      model: openai/gpt-4o-mini
  - model_name: middle
    litellm_params:
      model: openai/gpt-4o
";

fn names(snapshots: &[Vec<StateSnapshot>]) -> Vec<Vec<String>> {
    snapshots
        .iter()
        .map(|tagged| {
            tagged
                .iter()
                .map(|snapshot| snapshot.router_name.clone())
                .collect()
        })
        .collect()
}

fn sorted(cells: &[SnapshotCell]) -> Vec<(String, String)> {
    let mut order: Vec<(String, String)> = cells
        .iter()
        .map(|cell| (cell.request_type.to_string(), cell.model.clone()))
        .collect();
    order.sort();
    order
}

fn order(cells: &[SnapshotCell]) -> Vec<(String, String)> {
    cells
        .iter()
        .map(|cell| (cell.request_type.to_string(), cell.model.clone()))
        .collect()
}

#[test]
fn one_adaptive_deployment_gives_one_snapshot_named_after_its_model_name() {
    let Declarations { markers, facts } = load(TWO_ROUTERS);
    let registration = registration(false);
    registration
        .finalize_adaptive(&markers[..1], &facts)
        .unwrap();
    let snapshots = registration.published.load_full().adaptive_snapshots();
    assert_eq!(names(&snapshots), [["zeta"]]);
    let snapshot = &snapshots[0][0];
    assert_eq!(snapshot.available_models, ["small"]);
    assert_eq!(snapshot.cells.len(), 7);
    assert_eq!(order(&snapshot.cells), sorted(&snapshot.cells));
}

#[test]
fn a_complexity_router_with_adaptive_gives_its_placement_as_a_snapshot() {
    let (adaptive, facts) = complexity(
        "        tiers: {SIMPLE: small, MEDIUM: middle}\n        adaptive: true\n        deployment_affinity: false\n",
    );
    let registration = registration(false);
    register(&registration, &adaptive, &facts).unwrap();
    registration.finalize_adaptive(&[], &facts).unwrap();
    let published = registration.published.load_full();
    let snapshots = published.adaptive_snapshots();
    assert_eq!(names(&snapshots), [["tiered"]]);
    let strategy = &published.complexity.entries["tiered"][0].strategy;
    let placement = strategy
        .adaptive
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .snapshot()
        .unwrap();
    let snapshot = &snapshots[0][0];
    assert_eq!(snapshot.available_models, placement.available_models);
    assert_eq!(snapshot.weights, placement.weights);
    assert_eq!(snapshot.model_costs, placement.costs);
    assert_eq!(snapshot.cells, placement.cells);
    assert_eq!(order(&snapshot.cells), sorted(&snapshot.cells));
}

#[test]
fn two_names_keep_registration_order() {
    let Declarations { markers, facts } = load(TWO_ROUTERS);
    let registration = registration(false);
    registration.finalize_adaptive(&markers, &facts).unwrap();
    let snapshots = registration.published.load_full().adaptive_snapshots();
    assert_eq!(names(&snapshots), [["zeta"], ["alpha"]]);
}

#[test]
fn a_released_name_that_comes_back_goes_last() {
    let Declarations { markers, facts } = load(TWO_ROUTERS);
    let registration = registration(false);
    registration.finalize_adaptive(&markers, &facts).unwrap();
    let zeta = &markers[0];
    assert_eq!(zeta.key, key("zeta", &[]));
    drop(registration.release(&Release {
        model: &zeta.model,
        key: &zeta.key,
    }));
    let released = registration.published.load_full().adaptive_snapshots();
    assert_eq!(names(&released), [["alpha"]]);
    registration
        .finalize_adaptive(&markers[..1], &facts)
        .unwrap();
    let snapshots = registration.published.load_full().adaptive_snapshots();
    assert_eq!(names(&snapshots), [["alpha"], ["zeta"]]);
}

#[rstest]
#[case::standalone("zeta")]
#[case::complexity("tiered")]
fn adopted_cells_reach_the_snapshot(#[case] name: &str) {
    let Declarations { markers, facts } = load(TWO_ROUTERS);
    let (adaptive, complexity_facts) = complexity(
        "        tiers: {SIMPLE: small, MEDIUM: middle}\n        adaptive: true\n        deployment_affinity: false\n",
    );
    let registration = registration(false);
    register(&registration, &adaptive, &complexity_facts).unwrap();
    registration
        .finalize_adaptive(&markers[..1], &facts)
        .unwrap();
    let published = registration.published.load_full();
    let loaded = [SnapshotCell {
        request_type: RequestType::General,
        model: "small".to_owned(),
        alpha: 7.5_f64,
        beta: 2.5_f64,
        samples: 0_u64,
        quality_mean: 0.0_f64,
    }];
    published.adaptive.entries[name][0]
        .strategy
        .adopt_cells(&loaded);
    let snapshot = published
        .adaptive_snapshots()
        .into_iter()
        .flatten()
        .find(|snapshot| snapshot.router_name == name)
        .unwrap();
    let cell = snapshot
        .cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General && cell.model == "small")
        .unwrap();
    assert_eq!(cell.alpha.to_bits(), 7.5_f64.to_bits());
    assert_eq!(cell.beta.to_bits(), 2.5_f64.to_bits());
    assert_eq!(
        names(&published.adaptive_snapshots()),
        [["zeta"], ["tiered"]]
    );
}
