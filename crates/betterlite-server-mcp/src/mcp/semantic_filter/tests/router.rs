use crate::mcp::semantic_filter::error::SemanticFilterError;
use crate::mcp::semantic_filter::router::{RouteVector, ToolRouter};

fn router(top_k: usize, entries: Vec<(&str, &[f64], f64)>) -> ToolRouter {
    ToolRouter {
        top_k,
        routes: entries
            .into_iter()
            .map(|(name, vector, score_threshold)| RouteVector {
                name: name.to_owned(),
                vector: vector.to_vec(),
                score_threshold,
            })
            .collect(),
    }
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn new_stores_each_route_with_the_given_threshold() {
    let built = ToolRouter::new(&names(&["a"]), vec![vec![1.0_f64, 0.0_f64]], 5, 0.3_f64).unwrap();
    assert_eq!(built.top_k, 5);
    assert_eq!(built.routes.len(), 1);
    assert_eq!(built.routes[0].name, "a");
    assert!(built.routes[0].score_threshold.total_cmp(&0.3_f64).is_eq());
}

#[test]
fn new_rejects_a_zero_top_k() {
    let error =
        ToolRouter::new(&names(&["a"]), vec![vec![1.0_f64, 0.0_f64]], 0, 0.3_f64).unwrap_err();
    assert_eq!(error.to_string(), "top_k needs to be >= 1, but was: 0.");
}

#[test]
fn new_rejects_a_vector_count_mismatch() {
    let error = ToolRouter::new(
        &names(&["a", "b"]),
        vec![vec![1.0_f64, 0.0_f64]],
        5,
        0.3_f64,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        SemanticFilterError::VectorCount {
            expected: 2,
            returned: 1
        }
    ));
}

#[test]
fn new_rejects_a_zero_length_vector() {
    let error =
        ToolRouter::new(&names(&["a"]), vec![vec![0.0_f64, 0.0_f64]], 5, 0.3_f64).unwrap_err();
    assert!(error.to_string().contains("no magnitude"));
}

#[test]
fn new_rejects_vectors_of_different_widths() {
    let error = ToolRouter::new(
        &names(&["a", "b"]),
        vec![vec![1.0_f64, 0.0_f64], vec![1.0_f64]],
        5,
        0.3_f64,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("1 dimensions, not the expected 2")
    );
}

#[test]
fn new_accepts_no_routes() {
    let built = ToolRouter::new(&[], Vec::new(), 5, 0.3_f64).unwrap();
    assert!(built.routes.is_empty());
    assert!(
        built
            .select(&[1.0_f64, 0.0_f64], &[], 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn add_appends_routes_with_the_given_threshold() {
    let mut built = router(5, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    built
        .add(&names(&["b"]), vec![vec![0.0_f64, 1.0_f64]], 0.25_f64)
        .unwrap();
    assert_eq!(built.routes.len(), 2);
    assert_eq!(built.routes[1].name, "b");
    assert!(built.routes[1].score_threshold.total_cmp(&0.25_f64).is_eq());
}

#[test]
fn add_rejects_a_vector_count_mismatch() {
    let mut built = router(5, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    let error = built
        .add(&names(&["b", "c"]), vec![vec![0.0_f64, 1.0_f64]], 0.3_f64)
        .unwrap_err();
    assert!(matches!(
        error,
        SemanticFilterError::VectorCount {
            expected: 2,
            returned: 1
        }
    ));
    assert_eq!(built.routes.len(), 1);
}

#[test]
fn add_rejects_a_vector_of_another_width() {
    let mut built = router(5, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    let error = built
        .add(
            &names(&["b"]),
            vec![vec![1.0_f64, 0.0_f64, 0.0_f64]],
            0.3_f64,
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("3 dimensions, not the expected 2")
    );
    assert_eq!(built.routes.len(), 1);
}

#[test]
fn add_rejects_a_zero_length_vector_and_keeps_the_existing_routes() {
    let mut built = router(5, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    let error = built
        .add(&names(&["b"]), vec![vec![0.0_f64, 0.0_f64]], 0.3_f64)
        .unwrap_err();
    assert!(error.to_string().contains("no magnitude"));
    assert_eq!(built.routes.len(), 1);
}

#[test]
fn select_filters_routes_by_the_available_names() {
    let built = router(
        10,
        vec![
            ("high", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("low", &[0.0_f64, 1.0_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["low"]), 10)
        .unwrap();
    assert_eq!(matched, names(&["low"]));
}

#[test]
fn select_keeps_the_earliest_route_on_a_score_tie() {
    let built = router(
        1,
        vec![
            ("first", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("second", &[1.0_f64, 0.0_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["first", "second"]), 10)
        .unwrap();
    assert_eq!(matched, names(&["first"]));
}

#[test]
fn select_uses_the_first_routes_threshold() {
    let built = router(
        10,
        vec![
            ("a", &[0.6_f64, 0.8_f64], 0.95_f64),
            ("a", &[0.0_f64, 1.0_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["a"]), 10)
        .unwrap();
    assert!(matched.is_empty());
}

#[test]
fn select_averages_duplicate_route_scores() {
    let built = router(
        10,
        vec![
            ("a", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("b", &[0.8_f64, 0.6_f64], 0.0_f64),
            ("a", &[0.0_f64, 1.0_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["a", "b"]), 10)
        .unwrap();
    assert_eq!(matched, names(&["b", "a"]));
}

#[test]
fn select_skips_a_route_below_its_threshold() {
    let built = router(
        10,
        vec![
            ("kept", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("skipped", &[0.8_f64, 0.6_f64], 0.9_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["kept", "skipped"]), 10)
        .unwrap();
    assert_eq!(matched, names(&["kept"]));
}

#[test]
fn select_passes_a_route_at_a_zero_threshold_whatever_its_score() {
    let built = router(10, vec![("negative", &[-1.0_f64, 0.0_f64], 0.0_f64)]);
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["negative"]), 10)
        .unwrap();
    assert_eq!(matched, names(&["negative"]));
}

#[test]
fn select_stops_at_the_limit() {
    let built = router(
        10,
        vec![
            ("a", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("b", &[0.8_f64, 0.6_f64], 0.0_f64),
            ("c", &[0.6_f64, 0.8_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["a", "b", "c"]), 2)
        .unwrap();
    assert_eq!(matched, names(&["a", "b"]));
}

#[test]
fn select_with_a_zero_limit_keeps_one_route() {
    let built = router(
        10,
        vec![
            ("a", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("b", &[0.8_f64, 0.6_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["a", "b"]), 0)
        .unwrap();
    assert_eq!(matched, names(&["a"]));
}

#[test]
fn select_keeps_only_the_router_top_k_routes() {
    let built = router(
        1,
        vec![
            ("a", &[1.0_f64, 0.0_f64], 0.0_f64),
            ("b", &[0.8_f64, 0.6_f64], 0.0_f64),
        ],
    );
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["a", "b"]), 10)
        .unwrap();
    assert_eq!(matched, names(&["a"]));
}

#[test]
fn select_without_matching_names_returns_nothing() {
    let built = router(10, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    let matched = built
        .select(&[1.0_f64, 0.0_f64], &names(&["missing"]), 10)
        .unwrap();
    assert!(matched.is_empty());
}

#[test]
fn select_reports_a_query_of_another_width() {
    let built = router(10, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    let error = built
        .select(&[1.0_f64, 0.0_f64, 0.0_f64], &names(&["a"]), 10)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("2 dimensions, not the expected 3")
    );
}

#[test]
fn select_reports_a_zero_length_query() {
    let built = router(10, vec![("a", &[1.0_f64, 0.0_f64], 0.0_f64)]);
    let error = built
        .select(&[0.0_f64, 0.0_f64], &names(&["a"]), 10)
        .unwrap_err();
    assert!(error.to_string().contains("no magnitude"));
}
