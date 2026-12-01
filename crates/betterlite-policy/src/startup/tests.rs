#![cfg(test)]

use std::fmt::Debug;
use std::io;
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::layer::{Context, Layer};

use crate::attachment::AttachmentRegistry;
use crate::pipeline::json_value::JsonValue;
use crate::registry::PolicyRegistry;
use crate::validation::PolicyValidator;
use crate::validation::lookup::{GuardrailRegistry, NoDatabase, NoRouter};

use super::printer::print_policies_on_startup;
use super::{PolicyInitOptions, PolicyStartup, PolicyStartupError};

#[derive(Debug, thiserror::Error)]
#[error("guardrail registry unavailable")]
struct RegistryFailure;

struct FakeGuardrails(Vec<String>);

impl GuardrailRegistry for FakeGuardrails {
    type Error = RegistryFailure;

    fn list_guardrail_names(&self) -> Result<Vec<String>, RegistryFailure> {
        Ok(self.0.clone())
    }
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

type Entries = Arc<Mutex<Vec<(Level, String)>>>;

struct Capture(Entries);

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), visitor.0));
    }
}

struct Logs {
    entries: Entries,
    _guard: DefaultGuard,
}

impl Logs {
    fn capture() -> Self {
        let entries: Entries = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&entries)));
        Self {
            entries,
            _guard: set_default(subscriber),
        }
    }

    fn texts(&self, level: Level) -> Vec<String> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|(found, _)| *found == level)
            .map(|(_, message)| message.clone())
            .collect()
    }
}

fn texts(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| String::from(*value)).collect()
}

fn policies_config(text: &str) -> IndexMap<String, JsonValue> {
    serde_json::from_str(text).unwrap()
}

fn attachment_values(text: &str) -> Vec<JsonValue> {
    serde_json::from_str(text).unwrap()
}

const WITH_DB: PolicyInitOptions = PolicyInitOptions {
    validate_db: true,
    fail_on_error: true,
};
const WITHOUT_DB: PolicyInitOptions = PolicyInitOptions {
    validate_db: false,
    fail_on_error: true,
};
const LENIENT: PolicyInitOptions = PolicyInitOptions {
    validate_db: false,
    fail_on_error: false,
};

type TestStartup = PolicyStartup<FakeGuardrails, NoDatabase>;

fn startup(names: &[&str]) -> TestStartup {
    PolicyStartup::new(
        Arc::new(Mutex::new(PolicyRegistry::default())),
        Arc::new(Mutex::new(AttachmentRegistry::default())),
        PolicyValidator {
            guardrails: FakeGuardrails(texts(names)),
            database: None::<NoDatabase>,
            router: None::<NoRouter>,
        },
    )
}

#[test]
fn init_loads_a_valid_config_into_both_registries() {
    let logs = Logs::capture();
    let startup = startup(&["pii_blocker"]);
    let config = policies_config(r#"{"healthcare":{"guardrails":{"add":["pii_blocker"]}}}"#);
    let attachments = attachment_values(r#"[{"policy":"healthcare","scope":"*"}]"#);
    let result = startup
        .init_policies(&config, Some(&attachments), WITH_DB)
        .unwrap();
    assert!(result.valid);
    assert!(result.errors.is_empty());
    assert_eq!(startup.policies.lock().unwrap().policies.len(), 1);
    assert!(startup.attachments.lock().unwrap().initialized);
    let info = logs.texts(Level::INFO);
    assert!(info.contains(&"Initializing 1 policies...".to_owned()));
    assert!(info.contains(&"Successfully loaded 1 policies".to_owned()));
    assert!(info.contains(&"Successfully loaded 1 policy attachments".to_owned()));
}

#[test]
fn init_logs_errors_and_warnings_with_the_wire_error_type() {
    let logs = Logs::capture();
    let startup = startup(&["pii_blocker"]);
    let config = policies_config(
        r#"{"bad-add":{"guardrails":{"add":["missing"]}},"bad-remove":{"guardrails":{"remove":["missing"]}}}"#,
    );
    let result = startup.init_policies(&config, None, LENIENT).unwrap();
    assert!(!result.valid);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.warnings.len(), 1);
    assert_eq!(
        logs.texts(Level::ERROR),
        [
            "Policy validation error in 'bad-add': [invalid_guardrail] Guardrail 'missing' not found in guardrail registry"
        ]
    );
    assert_eq!(
        logs.texts(Level::WARN),
        [
            "Policy validation warning in 'bad-remove': [invalid_guardrail] Guardrail 'missing' in remove list not found in guardrail registry"
        ]
    );
    assert!(startup.policies.lock().unwrap().initialized);
}

#[test]
fn init_fails_with_name_and_message_lines_and_loads_nothing() {
    let startup = startup(&["pii_blocker"]);
    let config = policies_config(
        r#"{"bad-add":{"guardrails":{"add":["missing"]}},"also-bad":{"guardrails":{"add":["other"]}}}"#,
    );
    let error = startup
        .init_policies(&config, None, WITHOUT_DB)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Policy validation failed with 2 error(s):\n[bad-add] Guardrail 'missing' not found in guardrail registry\n[also-bad] Guardrail 'other' not found in guardrail registry"
    );
    assert!(!startup.policies.lock().unwrap().initialized);
    assert!(!startup.attachments.lock().unwrap().initialized);
}

#[test]
fn init_skips_attachments_when_the_list_is_absent_or_empty() {
    let without_attachments = startup(&[]);
    let config = policies_config(r#"{"plain":{}}"#);
    let result = without_attachments
        .init_policies(&config, None, WITHOUT_DB)
        .unwrap();
    assert!(result.valid);
    assert!(!without_attachments.attachments.lock().unwrap().initialized);
    let empty = startup(&[]);
    let empty_result = empty.init_policies(&config, Some(&[]), WITHOUT_DB).unwrap();
    assert!(empty_result.valid);
    assert!(!empty.attachments.lock().unwrap().initialized);
}

#[test]
fn init_keeps_policies_loaded_when_an_attachment_cannot_parse() {
    let logs = Logs::capture();
    let startup = startup(&[]);
    let config = policies_config(r#"{"plain":{}}"#);
    let attachments = attachment_values(r#"[{"teams":["team-a"]}]"#);
    let error = startup
        .init_policies(&config, Some(&attachments), WITHOUT_DB)
        .unwrap_err();
    assert!(matches!(error, PolicyStartupError::LoadAttachments { .. }));
    assert!(startup.policies.lock().unwrap().initialized);
    assert_eq!(startup.policies.lock().unwrap().policies.len(), 1);
    assert!(!startup.attachments.lock().unwrap().initialized);
    assert!(
        logs.texts(Level::ERROR)
            .iter()
            .any(|message| message.starts_with("Failed to load policy attachments: "))
    );
}

#[test]
fn init_reports_a_policy_that_cannot_parse_as_a_load_failure() {
    let logs = Logs::capture();
    let startup = startup(&[]);
    let config = policies_config(r#"{"broken":{"unknown":true}}"#);
    let error = startup.init_policies(&config, None, LENIENT).unwrap_err();
    assert!(matches!(error, PolicyStartupError::LoadPolicies { .. }));
    assert!(!startup.policies.lock().unwrap().initialized);
    assert!(
        logs.texts(Level::ERROR)
            .iter()
            .any(|message| message.starts_with("Failed to load policies: "))
    );
}

fn render(policies: &str, attachments: Option<&[JsonValue]>) -> String {
    let mut out = Vec::new();
    print_policies_on_startup(&mut out, &policies_config(policies), attachments).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn print_writes_the_header_and_the_no_attachments_warning() {
    assert_eq!(
        render("{}", None),
        concat!(
            "\x1b[92m\nLiteLLM Policy Engine: Loaded 0 policies\x1b[0m\n\n",
            "\n\x1b[93mWarning: No policy_attachments configured. Policies will not be applied to any requests.\x1b[0m\n",
            "\n"
        )
    );
    assert_eq!(
        render("{}", Some(&[])),
        concat!(
            "\x1b[92m\nLiteLLM Policy Engine: Loaded 0 policies\x1b[0m\n\n",
            "\n\x1b[93mWarning: No policy_attachments configured. Policies will not be applied to any requests.\x1b[0m\n",
            "\n"
        )
    );
}

#[test]
fn print_writes_every_policy_line() {
    let text = render(
        r#"{"healthcare":{"inherit":"baseline","description":"Base policy","guardrails":{"add":["pii_blocker"],"remove":["old"]},"condition":{"model":"gpt-4"}},"plain":{}}"#,
        None,
    );
    assert_eq!(
        text,
        concat!(
            "\x1b[92m\nLiteLLM Policy Engine: Loaded 2 policies\x1b[0m\n\n",
            "\x1b[94m  - healthcare (inherits: baseline)\x1b[0m\n",
            "      description: Base policy\n",
            "      guardrails.add: ['pii_blocker']\n",
            "      guardrails.remove: ['old']\n",
            "      condition.model: gpt-4\n",
            "\x1b[94m  - plain\x1b[0m\n",
            "\n\x1b[93mWarning: No policy_attachments configured. Policies will not be applied to any requests.\x1b[0m\n",
            "\n"
        )
    );
}

#[test]
fn print_writes_a_model_condition_list() {
    let text = render(
        r#"{"healthcare":{"condition":{"model":["gpt-4","gpt-4o"]}}}"#,
        None,
    );
    assert!(text.contains("      condition.model: ['gpt-4', 'gpt-4o']\n"));
}

#[test]
fn print_treats_an_empty_model_string_as_no_condition() {
    let text = render(r#"{"plain":{"condition":{"model":""}}}"#, None);
    assert!(!text.contains("condition.model"));
}

#[test]
fn print_treats_non_object_guardrails_and_condition_as_empty() {
    let text = render(
        r#"{"legacy":{"guardrails":["pii_blocker"],"condition":"gpt-4"},"other":{"guardrails":5}}"#,
        None,
    );
    assert!(!text.contains("guardrails.add"));
    assert!(!text.contains("guardrails.remove"));
    assert!(!text.contains("condition.model"));
}

#[test]
fn print_treats_empty_inherit_and_description_as_unset() {
    let text = render(r#"{"plain":{"inherit":"","description":""}}"#, None);
    assert!(!text.contains("inherits:"));
    assert!(!text.contains("description:"));
}

#[test]
fn print_skips_empty_guardrail_and_condition_lists() {
    let text = render(
        r#"{"empty":{"guardrails":{"add":[],"remove":[]},"condition":{"model":[]}}}"#,
        None,
    );
    assert!(!text.contains("guardrails.add"));
    assert!(!text.contains("guardrails.remove"));
    assert!(!text.contains("condition.model"));
}

#[test]
fn print_writes_each_attachment_scope_part() {
    let attachments = attachment_values(
        r#"[{"policy":"global","scope":"*","teams":["team-a"],"keys":["key-a","key-b"],"models":["gpt-4"]},{"policy":"team-only","teams":["team-a","team-b"]},{"teams":["team-c"]},{"policy":"everything"},{"policy":"empty","teams":[],"keys":[],"models":[]}]"#,
    );
    let text = render("{}", Some(&attachments));
    assert_eq!(
        text,
        concat!(
            "\x1b[92m\nLiteLLM Policy Engine: Loaded 0 policies\x1b[0m\n\n",
            "\n\x1b[93mPolicy Attachments: 5 attachment(s)\x1b[0m\n",
            "  - global -> scope=* (global), teams=['team-a'], keys=['key-a', 'key-b'], models=['gpt-4']\n",
            "  - team-only -> teams=['team-a', 'team-b']\n",
            "  - unknown -> teams=['team-c']\n",
            "  - everything -> all\n",
            "  - empty -> all\n",
            "\n"
        )
    );
}

#[test]
fn print_returns_the_write_error() {
    struct FailingWriter;

    impl io::Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let error =
        print_policies_on_startup(&mut FailingWriter, &policies_config("{}"), None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
}
