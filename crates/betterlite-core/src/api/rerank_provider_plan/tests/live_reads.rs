use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};

use super::*;

const FIREWORKS_NAMES: [&str; 4] = [
    "FIREWORKS_API_KEY",
    "FIREWORKS_AI_API_KEY",
    "FIREWORKSAI_API_KEY",
    "FIREWORKS_AI_TOKEN",
];

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording
        .answers
        .lock()
        .unwrap()
        .extend(environment(answers));
    Arc::new(recording)
}

// a dispatch whose LiveSecrets asks the recording reader for the hosted names and the live map for the rest
struct Live<'case> {
    case: Case<'case>,
    recording: Arc<RecordingReader>,
}

impl<'case> Live<'case> {
    fn new(
        ops: &'case FakeOps,
        settings: RerankSettings,
        answers: &[(&str, &str)],
        hosted: &[&str],
        map: &[(&str, &str)],
    ) -> Self {
        let recording = reader(answers);
        let mut case = Case::new(ops, settings, environment(map));
        case.secrets = live_with_reader(
            Arc::clone(&recording),
            Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
            Arc::new(AsyncMutex::new(environment(map))),
        );
        Self { case, recording }
    }

    fn run(&self, provider: &str, call: RerankCall) -> Result<RerankResponse, RerankException> {
        let identity = FakeIdentity::new(
            "rerank-v1",
            ProviderIdentity::Custom(provider.to_owned()),
            None,
            None,
        );
        self.case.dispatch(&identity, call, &mut logging_state())
    }

    fn reads(&self) -> Vec<String> {
        self.recording.reads.lock().unwrap().clone()
    }
}

fn last_send(ops: &FakeOps) -> SendSeen {
    ops.sends().pop().expect("the call reached the provider")
}

#[test]
fn a_hosted_voyage_key_comes_from_the_reader_over_the_map() {
    let ops = FakeOps::default();
    let live = Live::new(
        &ops,
        defaults(),
        &[("VOYAGE_API_KEY", "manager-key")],
        &["VOYAGE_API_KEY"],
        &[("VOYAGE_API_KEY", "map-key")],
    );
    live.run("voyage", rerank_call("voyage"))
        .expect("voyage dispatches");
    assert_eq!(last_send(&ops).api_key.as_deref(), Some("manager-key"));
    assert_eq!(live.reads(), ["VOYAGE_API_KEY"]);
}

#[test]
fn a_changed_answer_reaches_the_next_send() {
    let ops = FakeOps::default();
    let live = Live::new(
        &ops,
        defaults(),
        &[("VOYAGE_API_KEY", "first")],
        &["VOYAGE_API_KEY"],
        &[],
    );
    live.run("voyage", rerank_call("voyage"))
        .expect("the first call dispatches");
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("VOYAGE_API_KEY"), String::from("rotated"));
    live.run("voyage", rerank_call("voyage"))
        .expect("the second call dispatches");
    let keys: Vec<Option<String>> = ops.sends().into_iter().map(|send| send.api_key).collect();
    assert_eq!(
        keys,
        [Some(String::from("first")), Some(String::from("rotated"))]
    );
}

#[rstest]
#[case::the_token_last(&[("FIREWORKS_AI_TOKEN", "token")], "token", &FIREWORKS_NAMES)]
#[case::the_first_name_alone(&[("FIREWORKS_API_KEY", "first")], "first", &["FIREWORKS_API_KEY"])]
fn the_fireworks_names_read_in_order_until_one_answers(
    #[case] answers: &[(&str, &str)],
    #[case] key: &str,
    #[case] expected: &[&str],
) {
    let ops = FakeOps::default();
    let live = Live::new(&ops, defaults(), answers, &FIREWORKS_NAMES, &[]);
    live.run("fireworks_ai", rerank_call("fireworks_ai"))
        .expect("fireworks dispatches");
    assert_eq!(last_send(&ops).api_key.as_deref(), Some(key));
    assert_eq!(live.reads(), expected);
}

#[test]
fn a_voyage_call_naming_its_key_and_base_reads_nothing() {
    let ops = FakeOps::default();
    let names = ["VOYAGE_API_KEY", "VOYAGE_AI_API_KEY", "VOYAGE_API_BASE"];
    let live = Live::new(
        &ops,
        defaults(),
        &[("VOYAGE_API_KEY", "manager")],
        &names,
        &[],
    );
    let mut call = rerank_call("voyage");
    call.kwargs = with(&[
        ("api_key", Json::Text(String::from("call-key"))),
        ("api_base", Json::Text(String::from("https://call.test"))),
    ]);
    live.run("voyage", call).expect("voyage dispatches");
    let send = last_send(&ops);
    assert_eq!(send.api_key.as_deref(), Some("call-key"));
    assert_eq!(send.api_base.as_deref(), Some("https://call.test"));
    assert!(live.reads().is_empty());
}

#[test]
fn a_name_outside_hosted_keys_reads_the_map() {
    let ops = FakeOps::default();
    let live = Live::new(
        &ops,
        defaults(),
        &[("COHERE_API_BASE", "https://manager.test")],
        &["VOYAGE_API_KEY"],
        &[("COHERE_API_BASE", "https://map.test")],
    );
    live.run("cohere", rerank_call("cohere"))
        .expect("cohere dispatches");
    assert_eq!(
        last_send(&ops).api_base.as_deref(),
        Some("https://map.test")
    );
    assert!(live.reads().is_empty());
}

#[test]
fn nvidia_without_a_key_fails_before_its_base_name() {
    let ops = FakeOps::default();
    let live = Live::new(&ops, defaults(), &[], &["NVIDIA_NIM_API_BASE"], &[]);
    live.run("nvidia_nim", rerank_call("nvidia_nim"))
        .expect_err("nvidia raises without a key");
    assert!(live.reads().is_empty());
    assert!(ops.sends().is_empty());
}

#[test]
fn hosted_vllm_reads_its_key_then_its_base_before_it_fails() {
    let ops = FakeOps::default();
    let names = ["HOSTED_VLLM_API_KEY", "HOSTED_VLLM_API_BASE"];
    let live = Live::new(&ops, defaults(), &[], &names, &[]);
    let error = live
        .run("hosted_vllm", rerank_call("hosted_vllm"))
        .expect_err("hosted_vllm raises without a base");
    assert_eq!(
        error.message,
        "api_base must be provided for Hosted VLLM rerank. Set in call or via HOSTED_VLLM_API_BASE env var."
    );
    assert_eq!(live.reads(), names);
}

#[test]
fn a_settings_together_key_skips_the_together_name() {
    let ops = FakeOps::default();
    let mut settings = defaults();
    settings.togetherai_api_key = Some(SecretString::from("settings-key"));
    let live = Live::new(
        &ops,
        settings,
        &[("TOGETHERAI_API_KEY", "manager")],
        &["TOGETHERAI_API_KEY"],
        &[],
    );
    live.run("together_ai", rerank_call("together_ai"))
        .expect("together dispatches");
    assert_eq!(last_send(&ops).api_key.as_deref(), Some("settings-key"));
    assert!(live.reads().is_empty());
}
