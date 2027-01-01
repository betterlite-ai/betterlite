#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::builtins::case_ignores::pointer_problems;
use crate::builtins::expect_budget;
use crate::builtins::file_size::size_problem;
use crate::builtins::globs::glob_set;
use crate::builtins::module_tree::Walk;
use crate::builtins::oracle_groups::{
    GATEWAY, ROOT, case_packages, listed_operations, oracle_groups,
};
use crate::builtins::shared_names::{name_problems, shared_names};
use crate::error::GateError;
use crate::spec::catalog::FileSize;

const PIN: &str =
    "https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/";

#[test]
fn a_single_star_stays_inside_one_directory() {
    let set = glob_set(&["crates/*".to_owned()]).unwrap();
    assert!(set.is_match("crates/Cargo.toml"));
    assert!(!set.is_match("crates/probe/src/lib.rs"));
}

#[test]
fn a_double_star_crosses_directories() {
    let set = glob_set(&["crates/probe/**".to_owned(), "Cargo.toml".to_owned()]).unwrap();
    assert!(set.is_match("crates/probe/src/lib.rs"));
    assert!(set.is_match("Cargo.toml"));
    assert!(!set.is_match("crates/other/src/lib.rs"));
    assert!(!set.is_match("crates/probe-extra/src/lib.rs"));
}

#[test]
fn a_trailing_slash_covers_everything_in_the_folder() {
    let set = glob_set(&["crates/probe/src/settings/".to_owned()]).unwrap();
    assert!(set.is_match("crates/probe/src/settings/records.rs"));
    assert!(set.is_match("crates/probe/src/settings/deep/tests.rs"));
    assert!(!set.is_match("crates/probe/src/settings.rs"));
}

#[test]
fn a_task_file_pattern_matches_only_that_task() {
    let set = glob_set(&[".development/tasks/B208-*.yaml".to_owned()]).unwrap();
    assert!(set.is_match(".development/tasks/B208-http-proxies.yaml"));
    assert!(!set.is_match(".development/tasks/B2080-other.yaml"));
    assert!(!set.is_match(".development/backlog/B208.yaml"));
}

#[test]
fn the_expect_budget_counts_inner_and_outer_attributes() {
    let lines = [
        "#[expect(clippy::print_stdout, reason = \"the report is stdout\")]".to_owned(),
        "#![expect(dead_code, reason = \"wired in the next task\")]".to_owned(),
        "let budget = 1;".to_owned(),
    ];
    assert!(expect_budget::check(2, PIN, &lines, &[], &[]).is_empty());
    assert_eq!(expect_budget::check(1, PIN, &lines, &[], &[]).len(), 3);
}

#[test]
fn the_expect_budget_counts_python_casts_and_ignores_once_per_line() {
    let lines = [
        "    view = cast(Json, event.model_dump())  # https://github.com/BerriAI/litellm/blob/0/x.py#L1".to_owned(),
        "    value = typing.cast(\"dict[str, Json]\", raw)".to_owned(),
        "    total = run(x)  # type: ignore[misc]  # pyright: ignore[reportAny]".to_owned(),
        "import litellm.types.utils  # pyright:ignore[reportMissingTypeStubs]".to_owned(),
        "    hidden = ours._hidden_params  # noqa: SLF001".to_owned(),
    ];
    assert!(expect_budget::check(5, PIN, &[], &lines, &[]).is_empty());
    assert_eq!(expect_budget::check(4, PIN, &[], &lines, &[]).len(), 6);
}

#[test]
fn the_expect_budget_skips_python_lines_that_only_name_a_cast_or_a_hash() {
    let lines = [
        "    forecast(value)".to_owned(),
        "    broadcast(event)".to_owned(),
        "    color = \"#ffffff\"  # the theme's own white".to_owned(),
        "    note = \"type: ignore\"".to_owned(),
    ];
    assert!(expect_budget::check(0, PIN, &[], &lines, &[]).is_empty());
}

#[test]
fn the_expect_budget_shares_one_limit_between_rust_and_python() {
    let rust = ["#[expect(dead_code, reason = \"wired in the next task\")]".to_owned()];
    let python = ["    view = cast(Json, raw)".to_owned()];
    assert!(expect_budget::check(2, PIN, &rust, &python, &[]).is_empty());
    assert_eq!(expect_budget::check(1, PIN, &rust, &python, &[]).len(), 3);
}

#[test]
fn the_expect_budget_frees_an_oracle_helper_line_linked_to_litellm_at_the_pin() {
    let linked = format!("    view = cast(Json, event.model_dump())  # {PIN}litellm/utils.py#L10");
    let helper = [
        linked.clone(),
        "    view = cast(Json, raw)  # https://github.com/BerriAI/litellm/blob/0000000000000000000000000000000000000000/litellm/utils.py#L10".to_owned(),
        "    hidden = ours._hidden_params  # noqa: SLF001".to_owned(),
    ];
    assert!(expect_budget::check(2, PIN, &[], &[], &helper).is_empty());
    assert_eq!(expect_budget::check(1, PIN, &[], &[], &helper).len(), 3);
    assert_eq!(expect_budget::check(0, PIN, &[], &[linked], &[]).len(), 2);
}

#[test]
fn module_declaration_lines_do_not_count_toward_the_file_size() {
    let settings = FileSize {
        roots: vec!["crates".to_owned()],
        src_max_lines: 2,
        test_max_lines: 4,
    };
    let declarations = "pub mod alpha;\nmod beta;\npub mod gamma;\nuse std::fmt;\nfn run() {}\n";
    assert_eq!(
        size_problem("crates/probe/src/sections.rs", declarations, &settings),
        None
    );
    let code = "use std::fmt;\nmod inline {}\nfn run() {}\n";
    assert_eq!(
        size_problem("crates/probe/src/lib.rs", code, &settings).as_deref(),
        Some("crates/probe/src/lib.rs has 3 lines, limit is 2; split it along a real boundary")
    );
    assert_eq!(
        size_problem("crates/probe/src/tests.rs", code, &settings),
        None
    );
}

fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

#[test]
fn a_tests_file_its_parent_never_declares_is_not_reached() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    write(root, "src/lib.rs", "mod redirect;\n");
    write(root, "src/redirect.rs", "fn follow() {}\n");
    write(root, "src/redirect/tests.rs", "#[test]\nfn follows() {}\n");
    let walk = Walk::from_targets(&[root.join("src/lib.rs").as_path()]).unwrap();
    assert!(walk.reaches(&root.join("src/redirect.rs")));
    assert!(!walk.reaches(&root.join("src/redirect/tests.rs")));
}

#[test]
fn path_attributes_includes_inline_modules_and_mod_files_are_followed() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let lib = "mod alpha;\nmod beta;\n#[path = \"gamma_impl.rs\"]\nmod gamma;\nmod outer {\n    mod inner;\n}\ninclude!(\"spliced.rs\");\ninclude!(\"parts/declarations.rs\");\n";
    write(root, "src/lib.rs", lib);
    write(root, "src/alpha.rs", "#[cfg(test)]\nmod tests;\n");
    write(root, "src/alpha/tests.rs", "");
    write(root, "src/beta/mod.rs", "mod child;\n");
    write(root, "src/beta/child.rs", "");
    write(root, "src/gamma_impl.rs", "mod sibling;\n");
    write(root, "src/sibling.rs", "");
    write(root, "src/outer/inner.rs", "");
    write(root, "src/spliced.rs", "mod delta;\n");
    write(root, "src/delta.rs", "");
    write(
        root,
        "src/parts/declarations.rs",
        "#[path = \"piece.rs\"]\nmod piece;\n",
    );
    write(root, "src/parts/piece.rs", "");
    let walk = Walk::from_targets(&[root.join("src/lib.rs").as_path()]).unwrap();
    for path in [
        "src/alpha/tests.rs",
        "src/beta/child.rs",
        "src/gamma_impl.rs",
        "src/sibling.rs",
        "src/outer/inner.rs",
        "src/spliced.rs",
        "src/delta.rs",
        "src/parts/piece.rs",
    ] {
        assert!(walk.reaches(&root.join(path)), "{path} is not reached");
    }
}

#[test]
fn a_raw_identifier_module_reaches_its_plain_file() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    write(root, "src/lib.rs", "mod r#override;\n");
    write(root, "src/override.rs", "");
    let walk = Walk::from_targets(&[root.join("src/lib.rs").as_path()]).unwrap();
    assert!(walk.reaches(&root.join("src/override.rs")));
}

#[test]
fn files_an_item_macro_may_declare_count_as_reached() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    write(
        root,
        "src/lib.rs",
        "mod helpers;\nmacro_rules! noop { () => {} }\n",
    );
    write(root, "src/helpers.rs", "helper_group! { \"one\" => one }\n");
    write(root, "src/helpers/one.rs", "");
    write(root, "src/stray.rs", "");
    let walk = Walk::from_targets(&[root.join("src/lib.rs").as_path()]).unwrap();
    assert!(walk.reaches(&root.join("src/helpers/one.rs")));
    assert!(!walk.reaches(&root.join("src/stray.rs")));
}

#[test]
fn helper_case_pointers_start_with_a_field_of_the_answer() {
    let case = "kind: helper\nname: probe\ncompare:\n  ignore:\n    - pointer: \"\"\n      why: all\n    - pointer: /value/creator\n      why: generated\n    - pointer: /creator\n      why: generated\n    - pointer: value/creator\n      why: generated\n";
    let problems = pointer_problems("tools/oracle/cases/probe.yaml", case).unwrap();
    assert_eq!(problems.len(), 2);
    assert!(problems[0].contains("\"/creator\""));
    assert!(problems[1].contains("\"value/creator\""));
}

#[test]
fn http_case_pointers_are_left_to_the_oracle() {
    let case = "# a comment\nname: probe\ncompare:\n  headers: []\n  ignore:\n    - pointer: /id\n      why: random\n";
    assert!(
        pointer_problems("tools/oracle/cases/probe.yaml", case)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_free_function_cannot_take_a_shared_oracle_function_name() {
    let shared = BTreeSet::from(["invoke".to_owned(), "run_case".to_owned()]);
    let source = "fn run_case() {}\nimpl Op { fn invoke(&self) {} }\nfn outer() { fn invoke() {} }\nmod inner { pub(crate) fn run_case_file() {} }\n";
    let items = syn::parse_file(source).unwrap().items;
    let problems = name_problems("tools/oracle/src/probe.rs", &items, &shared);
    assert_eq!(problems.len(), 2);
    assert!(problems[0].starts_with("tools/oracle/src/probe.rs: fn run_case "));
    assert!(problems[1].starts_with("tools/oracle/src/probe.rs: fn invoke "));
}

#[test]
fn the_shared_oracle_functions_include_run_case_and_invoke() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let names = shared_names(&root).unwrap();
    assert!(names.contains("run_case") && names.contains("invoke"));
}

#[test]
fn a_helper_group_lists_its_operations_and_other_macros_list_none() {
    let file = syn::parse_file(
        "betterlite_oracle_helper_api::helper_group! {\n    \"auth_cache\" => cache, \"sso_roles\" => sso_roles,\n}\nthread_local! { static A: u8 = 0; }\n",
    )
    .unwrap();
    assert_eq!(
        listed_operations(&file.items).unwrap(),
        vec!["auth_cache".to_owned(), "sso_roles".to_owned()]
    );
}

#[test]
fn a_case_runs_where_its_operations_live() {
    let owners = BTreeMap::from([
        ("auth_cache".to_owned(), "betterlite-oracle-auth".to_owned()),
        ("mcp_names".to_owned(), "betterlite-oracle-mcp".to_owned()),
        ("b202".to_owned(), ROOT.to_owned()),
    ]);
    let helper = |calls: &str| {
        format!("kind: helper\nname: probe\nenv: {{}}\ncompare: {{ignore: []}}\n{calls}")
    };
    for (text, expected) in [
        (helper("call: {auth_cache: {}}\n"), vec!["betterlite-oracle-auth"]),
        (
            helper("call: {auth_cache: {}}\ncalls: [{mcp_names: {}}]\n"),
            vec!["betterlite-oracle-auth", "betterlite-oracle-mcp"],
        ),
        (helper("call: {auth_cache: {}}\ncalls: [{b202: {}}]\n"), vec![ROOT]),
        (
            "{\"kind\": \"helper\", \"name\": \"flow\", \"call\": {\"mcp_names\": {}}, \"env\": {}, \"compare\": {\"ignore\": []}}".to_owned(),
            vec!["betterlite-oracle-mcp"],
        ),
        ("kind: sdk_http\nname: probe\ncall: {anthropic_beta_config: {url: empty}}\n".to_owned(), vec![GATEWAY]),
        ("name: probe\nrequest: {method: GET}\n".to_owned(), vec![GATEWAY]),
    ] {
        let packages = case_packages(Path::new("case.yaml"), &text, &owners).unwrap();
        assert_eq!(packages.iter().map(String::as_str).collect::<Vec<_>>(), expected, "{text}");
    }
    assert!(matches!(
        case_packages(Path::new("case.yaml"), &helper("call: {nobody: {}}\n"), &owners),
        Err(GateError::UnknownOperation { operation, .. }) if operation == "nobody"
    ));
}

#[test]
fn the_oracle_groups_of_the_repository_find_a_group_crate_for_a_helper_folder() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lines = oracle_groups(
        &root,
        &[PathBuf::from(
            "tools/oracle/cases/helpers/mcp-server-encoding",
        )],
    )
    .unwrap();
    assert!(!lines.is_empty());
    assert!(
        lines.iter().all(|line| line
            .starts_with("betterlite-oracle-mcp tools/oracle/cases/helpers/mcp-server-encoding/")),
        "{lines:?}"
    );
}
