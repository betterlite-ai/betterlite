use rstest::rstest;

use crate::fuse_presets::ProfileText;
use crate::fuse_presets::error::FusePresetsError;
use crate::solver_math::within_quality_gap;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::{TierPool, TierSet};
use crate::two_solver_classifier::config::{Config, PromptVersion};
use crate::two_solver_classifier::decision::Decision;
use crate::two_solver_classifier::error::TwoSolverError;
use crate::two_solver_classifier::reply::{
    MAX_SOLVER_REPLY_BYTES, SCAN_BUDGET, first_object, parse_solver_reply,
};
use crate::two_solver_classifier::validation::{RouterInputs, validate_router};

use super::{
    base_tiers, calibration, configured, decision, drafting, inputs, model, number, parsed, pool,
    tier_set, verdict_json,
};

#[rstest]
#[case::epsilon_boundary(assert_epsilon_boundary)]
#[case::quality_gap_bounds(assert_quality_gap_bounds)]
#[case::output_token_bounds(assert_output_token_bounds)]
#[case::calibration_version_bounds(assert_calibration_version_bounds)]
#[case::calibration_coefficients(assert_calibration_coefficients)]
#[case::prompt_version_bound(assert_prompt_version_bound)]
#[case::verdict_schema_errors(assert_verdict_schema_errors)]
#[case::probability_bounds(assert_probability_bounds)]
#[case::blank_text(assert_blank_text)]
#[case::profile_text_bounds(assert_profile_text_bounds)]
#[case::reply_byte_bound(assert_reply_byte_bound)]
#[case::scan_budget(assert_scan_budget)]
#[case::reply_encoding(assert_reply_encoding)]
#[case::masked_constants_scan(assert_masked_constants_scan)]
#[case::router_validation(assert_router_validation)]
#[case::router_tier_models(assert_router_tier_models)]
fn two_solver_classifier_boundaries(#[case] check: fn()) {
    check();
}

fn boundary_decision(efficient: f64, capable: f64, max_quality_gap: f64) -> Decision {
    let mut drafted = drafting();
    drafted.max_quality_gap = max_quality_gap;
    let config = drafted.validate().unwrap();
    let efficient_text = efficient.to_string();
    let capable_text = capable.to_string();
    decision(&config, &efficient_text, &capable_text)
}

fn assert_epsilon_boundary() {
    assert!(within_quality_gap(0.0_f64, 0.1000000000000002_f64, 0.1_f64));
    assert!(!within_quality_gap(
        0.0_f64,
        0.1000000000000003_f64,
        0.1_f64
    ));
    assert!(within_quality_gap(
        0.0_f64,
        0.10000000000000023_f64,
        0.1_f64
    ));
    assert!(!within_quality_gap(0.0_f64, 0.100001_f64, 0.1_f64));
    assert!(within_quality_gap(0.5_f64, 0.5000000000000002_f64, 0.0_f64));
    assert!(!within_quality_gap(
        0.5_f64,
        0.5000000000000004_f64,
        0.0_f64
    ));
    assert!(within_quality_gap(0.9_f64, 0.5_f64, 0.0_f64));
    assert!(boundary_decision(0.0_f64, 0.1000000000000002_f64, 0.1_f64).use_efficient);
    assert!(!boundary_decision(0.0_f64, 0.1000000000000003_f64, 0.1_f64).use_efficient);
    assert!(boundary_decision(0.5_f64, 0.5000000000000002_f64, 0.0_f64).use_efficient);
    assert!(!boundary_decision(0.5_f64, 0.5000000000000004_f64, 0.0_f64).use_efficient);
    assert!(boundary_decision(0.9_f64, 0.5_f64, 0.0_f64).use_efficient);
    assert!(!boundary_decision(0.0_f64, 1.0_f64, 0.1_f64).use_efficient);
}

fn gap_error(gap: f64) -> TwoSolverError {
    let mut drafted = drafting();
    drafted.max_quality_gap = gap;
    drafted.validate().unwrap_err()
}

fn assert_quality_gap_bounds() {
    for gap in [0.0_f64, 1.0_f64] {
        let mut drafted = drafting();
        drafted.max_quality_gap = gap;
        assert_eq!(
            drafted.validate().unwrap().max_quality_gap.to_bits(),
            gap.to_bits()
        );
    }
    for gap in [
        number("-0.1"),
        1.0000001_f64,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        match gap_error(gap) {
            TwoSolverError::QualityGap { value } => assert_eq!(value.to_bits(), gap.to_bits()),
            other => panic!("wrong error: {other:?}"),
        }
    }
}

fn assert_output_token_bounds() {
    let mut drafted = drafting();
    drafted.max_output_tokens = 0;
    assert!(matches!(
        drafted.validate().unwrap_err(),
        TwoSolverError::MaxOutputTokens
    ));
    for tokens in [1_u32, u32::MAX] {
        let mut drafted = drafting();
        drafted.max_output_tokens = tokens;
        assert_eq!(drafted.validate().unwrap().max_output_tokens, tokens);
    }
}

fn calibration_version_error(version: &str) -> TwoSolverError {
    let mut drafted = drafting();
    drafted.calibration = Some(calibration(version, (1.0_f64, 0.0_f64), (1.0_f64, 0.0_f64)));
    drafted.validate().unwrap_err()
}

fn assert_calibration_version_bounds() {
    for version in ["", "   ", "\t\n"] {
        match calibration_version_error(version) {
            TwoSolverError::CalibrationVersion { characters } => assert_eq!(characters, 0),
            other => panic!("wrong error: {other:?}"),
        }
    }
    let longest = "v".repeat(512);
    let mut drafted = drafting();
    drafted.calibration = Some(calibration(
        &longest,
        (1.0_f64, 0.0_f64),
        (1.0_f64, 0.0_f64),
    ));
    let calibration = drafted.validate().unwrap().calibration.unwrap();
    assert_eq!(calibration.version, longest);
    match calibration_version_error(&"v".repeat(513)) {
        TwoSolverError::CalibrationVersion { characters } => assert_eq!(characters, 513),
        other => panic!("wrong error: {other:?}"),
    }
    let mut drafted = drafting();
    drafted.calibration = Some(calibration(
        "  v1  ",
        (1.0_f64, 0.0_f64),
        (1.0_f64, 0.0_f64),
    ));
    assert_eq!(
        drafted.validate().unwrap().calibration.unwrap().version,
        "v1"
    );
}

fn coefficient_error(efficient: (f64, f64), capable: (f64, f64)) -> TwoSolverError {
    let mut drafted = drafting();
    drafted.calibration = Some(calibration("v1", efficient, capable));
    drafted.validate().unwrap_err()
}

fn assert_calibration_coefficients() {
    for slope in [
        0.0_f64,
        number("-1"),
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        match coefficient_error((slope, 0.0_f64), (1.0_f64, 0.0_f64)) {
            TwoSolverError::CalibrationSlope { value } => {
                assert_eq!(value.to_bits(), slope.to_bits())
            }
            other => panic!("wrong error: {other:?}"),
        }
    }
    let mut drafted = drafting();
    drafted.calibration = Some(calibration("v1", (0.25_f64, -1.5_f64), (2.0_f64, 3.0_f64)));
    drafted.validate().unwrap();
    for intercept in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        match coefficient_error((1.0_f64, intercept), (1.0_f64, 0.0_f64)) {
            TwoSolverError::CalibrationIntercept { value } => {
                assert_eq!(value.to_bits(), intercept.to_bits());
            }
            other => panic!("wrong error: {other:?}"),
        }
        match coefficient_error((1.0_f64, 0.0_f64), (1.0_f64, intercept)) {
            TwoSolverError::CalibrationIntercept { value } => {
                assert_eq!(value.to_bits(), intercept.to_bits());
            }
            other => panic!("wrong error: {other:?}"),
        }
    }
}

fn assert_prompt_version_bound() {
    assert_eq!(
        PromptVersion::parse("llm-v2-1").unwrap(),
        PromptVersion::LlmV2One
    );
    for version in ["", "LLM-V2-1", "llm-v2-2", "llm-v2-1 "] {
        match PromptVersion::parse(version) {
            Err(TwoSolverError::PromptVersion { value }) => assert_eq!(value, version),
            other => panic!("wrong result: {other:?}"),
        }
    }
}

fn parse_error(input: &str) -> TwoSolverError {
    parse_solver_reply(input.as_bytes()).unwrap_err()
}

fn assert_schema_error(input: &str) {
    assert!(
        matches!(parse_error(input), TwoSolverError::VerdictSchema { .. }),
        "expected a schema error for {input}"
    );
}

fn assert_verdict_schema_errors() {
    let base = verdict_json("0.5", "0.5");
    let mutations = [
        ("\"crux\"", "\"extra\":1,\"crux\""),
        (
            "\"verification\":\"partial\"",
            "\"verification\":\"partial\",\"extra\":1",
        ),
        (
            "\"reasoning\":\"multistep\"",
            "\"reasoning\":\"multistep\",\"depth\":1",
        ),
        (
            "\"likely_failure\":\"efficient fails\"",
            "\"likely_failure\":\"efficient fails\",\"extra\":1",
        ),
        ("\"forecasts\":{", "\"forecasts\":{\"extra\":1,"),
        ("\"multistep\"", "\"deep\""),
        ("\"coupled\"", "\"wide\""),
        ("\"ambiguous\"", "\"fuzzy\""),
        ("\"partial\"", "\"maybe\""),
        ("\"verification\":\"partial\",", ""),
        ("\"p_solve\":0.5", "\"p_solve\":\"0.5\""),
        ("\"p_solve\":0.5", "\"p_solve\":true"),
        (
            "\"crux\":\"the crux\"",
            "\"crux\":\"first\",\"crux\":\"the crux\"",
        ),
    ];
    for (from, to) in mutations {
        assert_schema_error(&base.replace(from, to));
    }
    for token in ["NaN", "Infinity", "-Infinity", "1e999", "-1e999"] {
        assert_schema_error(&base.replace("\"p_solve\":0.5", &format!("\"p_solve\":{token}")));
    }
}

fn verdict_error(efficient: &str, capable: &str) -> TwoSolverError {
    parse_error(&verdict_json(efficient, capable))
}

fn assert_probability_bounds() {
    assert_probability_edges();
    assert_probability_rejections();
}

fn assert_probability_edges() {
    let edges = parsed(&verdict_json("0", "1"));
    assert_eq!(
        edges.forecasts.efficient.p_solve.to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(edges.forecasts.capable.p_solve.to_bits(), 1.0_f64.to_bits());
    let negative_zero = parsed(&verdict_json("-0.0", "0.000001"));
    assert_eq!(
        negative_zero.forecasts.efficient.p_solve.to_bits(),
        number("-0.0").to_bits()
    );
    assert_eq!(
        negative_zero.forecasts.capable.p_solve.to_bits(),
        0.000001_f64.to_bits()
    );
    let just_inside = parsed(&verdict_json("0.999999", "1.0"));
    assert_eq!(
        just_inside.forecasts.efficient.p_solve.to_bits(),
        0.999999_f64.to_bits()
    );
}

fn assert_probability_rejections() {
    for efficient in ["-0.000001", "1.000001", "-1", "2"] {
        match verdict_error(efficient, "0.5") {
            TwoSolverError::SolveProbability { forecast, value } => {
                assert_eq!(forecast, "efficient");
                assert_eq!(value.to_bits(), number(efficient).to_bits());
            }
            other => panic!("wrong error: {other:?}"),
        }
    }
    match verdict_error("0.5", "1.5") {
        TwoSolverError::SolveProbability { forecast, value } => {
            assert_eq!(forecast, "capable");
            assert_eq!(value.to_bits(), number("1.5").to_bits());
        }
        other => panic!("wrong error: {other:?}"),
    }
    for token in ["NaN", "Infinity", "-Infinity"] {
        let nonfinite =
            verdict_json("0.5", "0.5").replace("\"p_solve\":0.5", &format!("\"p_solve\":{token}"));
        assert!(matches!(
            parse_error(&nonfinite),
            TwoSolverError::VerdictSchema { .. }
        ));
    }
}

fn assert_blank_text() {
    for blank in ["", " ", " \\t\\n "] {
        let crux = verdict_json("0.5", "0.5").replacen("\"the crux\"", &format!("\"{blank}\""), 1);
        assert!(matches!(parse_error(&crux), TwoSolverError::BlankCrux));
    }
    let padded = verdict_json("0.5", "0.5")
        .replacen("\"the crux\"", "\"  crux  \"", 1)
        .replacen("\"efficient fails\"", "\"  efficient failure  \"", 1)
        .replacen("\"capable fails\"", "\"\\tcapable failure\\t\"", 1);
    let verdict = parse_solver_reply(padded.as_bytes()).unwrap();
    assert_eq!(verdict.crux, "crux");
    assert_eq!(
        verdict.forecasts.efficient.likely_failure,
        "efficient failure"
    );
    assert_eq!(verdict.forecasts.capable.likely_failure, "capable failure");
    let efficient = verdict_json("0.5", "0.5").replace("\"efficient fails\"", "\"  \"");
    match parse_error(&efficient) {
        TwoSolverError::BlankFailure { forecast } => assert_eq!(forecast, "efficient"),
        other => panic!("wrong error: {other:?}"),
    }
    let capable = verdict_json("0.5", "0.5").replace("\"capable fails\"", "\"\"");
    match parse_error(&capable) {
        TwoSolverError::BlankFailure { forecast } => assert_eq!(forecast, "capable"),
        other => panic!("wrong error: {other:?}"),
    }
}

fn assert_profile_text_bounds() {
    let exact = "x".repeat(4000);
    assert_eq!(
        ProfileText::try_from(exact.clone()).unwrap().as_ref(),
        exact
    );
    let Err(FusePresetsError::TextTooLong { length, limit }) =
        ProfileText::try_from("x".repeat(4001))
    else {
        panic!("4001 characters must be refused as too long");
    };
    assert_eq!(length, 4001);
    assert_eq!(limit, 4000);
    let unicode = "\u{e9}".repeat(4000);
    assert_eq!(
        ProfileText::try_from(unicode.clone()).unwrap().as_ref(),
        unicode
    );
    assert!(
        ProfileText::try_from("\u{e9}".repeat(4001)).is_err(),
        "4001 characters must be refused however they are encoded"
    );
    let padded = format!("  {}  ", "x".repeat(4000));
    assert_eq!(
        ProfileText::try_from(padded).unwrap().as_ref(),
        "x".repeat(4000)
    );
    assert!(matches!(
        ProfileText::try_from("   ".to_owned()),
        Err(FusePresetsError::TextTooShort)
    ));
}

fn assert_reply_byte_bound() {
    assert_eq!(MAX_SOLVER_REPLY_BYTES, 1_048_576);
    assert_eq!(MAX_SOLVER_REPLY_BYTES, 0x0010_0000);
    let mut padded = verdict_json("0.5", "0.5");
    padded.push_str(&" ".repeat(MAX_SOLVER_REPLY_BYTES - padded.len()));
    assert_eq!(padded.len(), MAX_SOLVER_REPLY_BYTES);
    parse_solver_reply(padded.as_bytes()).unwrap();
    padded.push(' ');
    match parse_solver_reply(padded.as_bytes()) {
        Err(TwoSolverError::ReplyTooLarge { bytes, limit }) => {
            assert_eq!(bytes, MAX_SOLVER_REPLY_BYTES + 1);
            assert_eq!(limit, MAX_SOLVER_REPLY_BYTES);
        }
        other => panic!("wrong result: {other:?}"),
    }
    let mut late_object = " ".repeat(MAX_SOLVER_REPLY_BYTES);
    late_object.push('{');
    assert!(matches!(
        parse_solver_reply(late_object.as_bytes()),
        Err(TwoSolverError::ReplyTooLarge { .. })
    ));
}

fn assert_scan_budget() {
    assert_eq!(SCAN_BUDGET, 16_777_216);
    assert_eq!(SCAN_BUDGET, MAX_SOLVER_REPLY_BYTES.saturating_mul(16));
    let single_line = "{\"a\":} {\"b\":1}";
    assert_eq!(first_object(single_line, 6), Some("{\"b\":1}"));
    assert_eq!(first_object(single_line, 5), None);
    let multiline = "{\n]:\n{\"b\":1}";
    assert_eq!(first_object(multiline, 3), Some("{\"b\":1}"));
    assert_eq!(first_object(multiline, 2), None);
    let prose = format!("prose {{not json}} then {}", verdict_json("0.5", "0.5"));
    parse_solver_reply(prose.as_bytes()).unwrap();
}

fn assert_reply_encoding() {
    match parse_solver_reply(&[b'{', 0xff, b'}']) {
        Err(TwoSolverError::ReplyNotText { source }) => {
            assert!(!source.to_string().is_empty());
        }
        other => panic!("wrong result: {other:?}"),
    }
    let with_bom = format!("\u{feff}{}", verdict_json("0.5", "0.5"));
    parse_solver_reply(with_bom.as_bytes()).unwrap();
    let braces_in_text = verdict_json("0.5", "0.5").replace("the crux", "uses { and } freely");
    parse_solver_reply(braces_in_text.as_bytes()).unwrap();
    let constants_in_text =
        verdict_json("0.5", "0.5").replace("the crux", "NaN Infinity -Infinity");
    parse_solver_reply(constants_in_text.as_bytes()).unwrap();
    let aside = format!(
        "an aside {{\"note\": \"a }} brace\"}} then {}",
        verdict_json("0.5", "0.5")
    );
    assert_schema_error(&aside);
    assert!(matches!(
        parse_solver_reply(b"no object here"),
        Err(TwoSolverError::NoVerdictObject)
    ));
}

// a reply whose only object holds a constant: the scan masks it, and serde still refuses its value
fn assert_masked_constants_scan() {
    for reply in [
        "{\"p_solve\":NaN}",
        "{\"p_solve\":Infinity}",
        "{\"p_solve\":-Infinity}",
        "{\"crux\":\"x\",\"p_solve\":NaN}",
        "{\"p_solve\":NaN,\"crux\":\"x\"}",
    ] {
        assert_eq!(first_object(reply, SCAN_BUDGET), Some(reply));
        assert_schema_error(reply);
    }
}

fn assert_prompt_override(config: &Config, input: &RouterInputs<'_>) {
    assert!(matches!(
        validate_router(Some(config), input),
        Err(TwoSolverError::PromptOverride)
    ));
}

fn assert_built_in_tiers_only(config: &Config, input: &RouterInputs<'_>) {
    assert!(matches!(
        validate_router(Some(config), input),
        Err(TwoSolverError::BuiltInTiersOnly)
    ));
}

fn assert_router_validation() {
    let config = configured();
    let tiers = base_tiers();
    let mut heuristic = inputs(&tiers);
    heuristic.classifier_type = ClassifierKind::Heuristic;
    validate_router(None, &heuristic).unwrap();
    assert!(matches!(
        validate_router(Some(&config), &heuristic),
        Err(TwoSolverError::ConfigWithoutType)
    ));
    assert!(matches!(
        validate_router(None, &inputs(&tiers)),
        Err(TwoSolverError::ConfigRequired)
    ));
    let mut fallback = inputs(&tiers);
    fallback.classifier_fallback = ClassifierFallback::DefaultModel;
    assert!(matches!(
        validate_router(Some(&config), &fallback),
        Err(TwoSolverError::FallbackOverride)
    ));
    assert_router_flags(&config, &tiers);
    assert_router_tier_names(&config, &tiers);
    assert_router_tier_sets(&config);
}

fn assert_router_flags(config: &Config, tiers: &TierSet) {
    let mut adaptive = inputs(tiers);
    adaptive.adaptive = true;
    assert_built_in_tiers_only(config, &adaptive);
    let mut defined = base_tiers();
    defined.definitions = Some(Vec::new());
    assert_built_in_tiers_only(config, &inputs(&defined));
    let mut non_reasoning = base_tiers();
    non_reasoning.non_reasoning = true;
    assert_built_in_tiers_only(config, &inputs(&non_reasoning));
    let mut prompt = inputs(tiers);
    prompt.classification_prompt = Some("");
    assert_prompt_override(config, &prompt);
    let mut examples = inputs(tiers);
    examples.classification_examples = Some("");
    assert_prompt_override(config, &examples);
    let mut override_flag = inputs(tiers);
    override_flag.classifier_prompt_override = true;
    assert_prompt_override(config, &override_flag);
}

fn assert_router_tier_names(config: &Config, tiers: &TierSet) {
    let mut unknown_efficient = config.clone();
    unknown_efficient.efficient_tier = "NOPE".to_owned();
    match validate_router(Some(&unknown_efficient), &inputs(tiers)) {
        Err(TwoSolverError::UnknownTier { field, tier }) => {
            assert_eq!(field, "efficient_tier");
            assert_eq!(tier, "NOPE");
        }
        other => panic!("wrong result: {other:?}"),
    }
    let mut unknown_capable = config.clone();
    unknown_capable.capable_tier = "NOPE".to_owned();
    match validate_router(Some(&unknown_capable), &inputs(tiers)) {
        Err(TwoSolverError::UnknownTier { field, tier }) => {
            assert_eq!(field, "capable_tier");
            assert_eq!(tier, "NOPE");
        }
        other => panic!("wrong result: {other:?}"),
    }
    let mut reversed = config.clone();
    reversed.efficient_tier = "REASONING".to_owned();
    reversed.capable_tier = "SIMPLE".to_owned();
    assert!(matches!(
        validate_router(Some(&reversed), &inputs(tiers)),
        Err(TwoSolverError::TierOrder)
    ));
}

fn assert_router_tier_sets(config: &Config) {
    let three = tier_set(
        &["efficient-model"],
        &["capable-model"],
        Some(("MEDIUM", &["medium-model"])),
    );
    assert!(matches!(
        validate_router(Some(config), &inputs(&three)),
        Err(TwoSolverError::TierSetMismatch)
    ));
    let mut empty_capable = base_tiers();
    empty_capable
        .pools
        .insert("REASONING".to_owned(), pool(&[]));
    assert!(matches!(
        validate_router(Some(config), &inputs(&empty_capable)),
        Err(TwoSolverError::TierSetMismatch)
    ));
    let swapped = tier_set(&["efficient-model"], &[], Some(("EXTRA", &["extra-model"])));
    assert!(matches!(
        validate_router(Some(config), &inputs(&swapped)),
        Err(TwoSolverError::TierSetMismatch)
    ));
    let mut absent_efficient = base_tiers();
    absent_efficient
        .pools
        .insert("SIMPLE".to_owned(), pool(&[]));
    absent_efficient
        .pools
        .insert("MEDIUM".to_owned(), pool(&["medium-model"]));
    assert!(matches!(
        validate_router(Some(config), &inputs(&absent_efficient)),
        Err(TwoSolverError::TierSetMismatch)
    ));
    let mut absent_capable = base_tiers();
    absent_capable
        .pools
        .insert("REASONING".to_owned(), pool(&[]));
    absent_capable
        .pools
        .insert("MEDIUM".to_owned(), pool(&["medium-model"]));
    assert!(matches!(
        validate_router(Some(config), &inputs(&absent_capable)),
        Err(TwoSolverError::TierSetMismatch)
    ));
}

fn assert_router_tier_models() {
    assert_tier_model_groups();
    assert_tier_models_distinct();
}

fn assert_tier_model_groups() {
    let config = configured();
    let mut two_efficient = base_tiers();
    two_efficient
        .pools
        .insert("SIMPLE".to_owned(), pool(&["a", "b"]));
    match validate_router(Some(&config), &inputs(&two_efficient)) {
        Err(TwoSolverError::TierModelGroup { tier }) => assert_eq!(tier, "SIMPLE"),
        other => panic!("wrong result: {other:?}"),
    }
    let mut two_capable = base_tiers();
    two_capable
        .pools
        .insert("REASONING".to_owned(), pool(&["c1", "c2"]));
    match validate_router(Some(&config), &inputs(&two_capable)) {
        Err(TwoSolverError::TierModelGroup { tier }) => assert_eq!(tier, "REASONING"),
        other => panic!("wrong result: {other:?}"),
    }
    let mut blank_pool = base_tiers();
    blank_pool.pools.insert("SIMPLE".to_owned(), pool(&[""]));
    match validate_router(Some(&config), &inputs(&blank_pool)) {
        Err(TwoSolverError::TierModelGroup { tier }) => assert_eq!(tier, "SIMPLE"),
        other => panic!("wrong result: {other:?}"),
    }
    let mut blank_single = base_tiers();
    blank_single
        .pools
        .insert("SIMPLE".to_owned(), TierPool::Single(model(" ")));
    match validate_router(Some(&config), &inputs(&blank_single)) {
        Err(TwoSolverError::TierModelGroup { tier }) => assert_eq!(tier, "SIMPLE"),
        other => panic!("wrong result: {other:?}"),
    }
}

fn assert_tier_models_distinct() {
    let config = configured();
    let mut empty_single = base_tiers();
    empty_single
        .pools
        .insert("SIMPLE".to_owned(), TierPool::Single(model("")));
    assert!(matches!(
        validate_router(Some(&config), &inputs(&empty_single)),
        Err(TwoSolverError::TierSetMismatch)
    ));
    let mut same = base_tiers();
    same.pools.insert("SIMPLE".to_owned(), pool(&["same"]));
    same.pools.insert("REASONING".to_owned(), pool(&["same"]));
    match validate_router(Some(&config), &inputs(&same)) {
        Err(TwoSolverError::SameTierModel { model: named }) => assert_eq!(named, "same"),
        other => panic!("wrong result: {other:?}"),
    }
    let mut mixed = base_tiers();
    mixed.pools.insert(
        "SIMPLE".to_owned(),
        TierPool::Single(model("efficient-model")),
    );
    mixed
        .pools
        .insert("REASONING".to_owned(), pool(&["capable-model"]));
    validate_router(Some(&config), &inputs(&mixed)).unwrap();
}
