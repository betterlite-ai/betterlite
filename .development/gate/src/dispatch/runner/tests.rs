#![cfg(test)]

use std::fs;
use std::path::Path;

use crate::dispatch::runner::{Invocation, Reply, claude_reply, env_pairs, expand, reply};
use crate::spec::agents::{OutputMode, PLACEHOLDERS, Rung};

#[test]
fn every_placeholder_gets_its_own_value() {
    let rung = Rung {
        runner: "codex-worker".to_owned(),
        model: "r".to_owned(),
        effort: "e".to_owned(),
        attempts: 1,
        timeout_minutes: 1,
        fix_model: None,
        tasks: None,
    };
    let invocation = Invocation {
        worktree: Path::new("/w"),
        git_common_dir: Path::new("/g"),
        net: Path::new("/n"),
        home: Path::new("/h"),
        sandbox_settings: Path::new("/z"),
        writable_roots: "[\"/g\"]",
        schema: Path::new("/s"),
        output: Path::new("/o"),
        instructions: Path::new("/i"),
        log: Path::new("/l"),
        prompt: "",
        session: Some("s"),
        model: "m",
    };
    let argument = "{home}|{model}|{git_common_dir}|{worktree}|{schema_text}|{effort}|{schema}|{output}|{instructions}|{writable_roots}|{sandbox_settings}|{session}";
    let expanded = expand(argument, &rung, &invocation, "t").unwrap();
    assert_eq!(expanded, "/h|m|/g|/w|t|e|/s|/o|/i|[\"/g\"]|/z|s");
    for name in PLACEHOLDERS {
        let alone = expand(&format!("{{{name}}}"), &rung, &invocation, "t").unwrap();
        assert!(!alone.contains('{'), "{name} was not expanded");
    }
}

#[test]
fn a_structured_answer_is_the_claude_answer() {
    let text = r#"{"structured_output":{"task":"B171"},"result":"done"}"#;
    assert_eq!(
        claude_reply(text).unwrap().answer.as_deref(),
        Some(r#"{"task":"B171"}"#)
    );
}

#[test]
fn a_json_result_stands_in_when_the_structured_output_is_missing() {
    let text = r#"{"result":"{\"task\":\"B171\",\"status\":\"done\"}","stop_reason":"tool_use"}"#;
    assert_eq!(
        claude_reply(text).unwrap().answer.as_deref(),
        Some(r#"{"task":"B171","status":"done"}"#)
    );
}

#[test]
fn a_prose_result_is_no_answer() {
    let text = r#"{"result":"I could not finish."}"#;
    assert_eq!(claude_reply(text).unwrap().answer, None);
}

#[test]
fn empty_stdout_after_a_timeout_is_no_answer() {
    let nothing = Reply {
        answer: None,
        session: None,
    };
    assert_eq!(claude_reply("").unwrap(), nothing);
    assert_eq!(claude_reply("\n").unwrap(), nothing);
}

#[test]
fn the_session_id_comes_back_with_the_answer() {
    let text = r#"{"structured_output":{"task":"B171"},"session_id":"cdaf2939"}"#;
    assert_eq!(
        claude_reply(text).unwrap(),
        Reply {
            answer: Some(r#"{"task":"B171"}"#.to_owned()),
            session: Some("cdaf2939".to_owned()),
        }
    );
}

#[test]
fn an_env_file_gives_its_names_and_values_without_quotes() {
    let text = "# DeepSeek\n\nBASE=https://api.example.test/anthropic\nMODEL='flash[1m]'\nEMPTY=\n";
    let pairs = env_pairs(text, Path::new("/e")).unwrap();
    assert_eq!(
        pairs,
        [
            (
                "BASE".to_owned(),
                "https://api.example.test/anthropic".to_owned()
            ),
            ("MODEL".to_owned(), "flash[1m]".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ]
    );
}

#[test]
fn an_env_line_without_a_value_names_its_line_and_not_its_text() {
    let error = env_pairs("A=1\nsecret-text\n", Path::new("/e"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("line 2 of /e"), "{error}");
    assert!(!error.contains("secret-text"), "{error}");
}

#[test]
fn an_empty_answer_file_is_no_answer() {
    // codex at its usage limit leaves an empty last message, and only no answer lets the limit marker count
    let folder = tempfile::tempdir().unwrap();
    let output = folder.path().join("attempt-1-reviewer.json");
    fs::write(&output, "\n").unwrap();
    let stdout = output.with_extension("stdout");
    assert_eq!(
        reply(OutputMode::File, &output, &stdout).unwrap().answer,
        None
    );
}
