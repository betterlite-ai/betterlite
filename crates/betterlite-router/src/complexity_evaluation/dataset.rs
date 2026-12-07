use betterlite_config::sections::complexity_scoring as section;
use serde::Deserialize;

use crate::complexity_evaluation::Attribution;
use crate::complexity_evaluation::error::EvaluationError;
use crate::complexity_evaluation::outcome::RunOutcome;
use crate::complexity_scoring::classify::{ClassificationOutcome, PromptInput, Scorer};
use crate::complexity_scoring::config::Config;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};

const CORPUS: &str = include_str!("fixtures/eval_cases.json");
const PROMPT_PREVIEW_CHARS: usize = 80;

// the pinned LiteLLM evaluation dataset, verbatim, with its own attribution beside the cases
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalCase {
    pub prompt: String,
    pub expected_tier: ComplexityTier,
    pub description: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub acceptable_tiers: Option<Vec<ComplexityTier>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CorpusFile {
    source: String,
    version: String,
    commit: String,
    cases: Vec<EvalCase>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Corpus {
    pub attribution: Attribution,
    pub cases: Vec<EvalCase>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaseOutcome {
    pub case: usize,
    pub description: String,
    pub prompt: String,
    pub expected: ComplexityTier,
    pub actual: Tier,
    pub score: f64,
    pub signals: Vec<String>,
    pub acceptable: Option<Vec<ComplexityTier>>,
    pub exact: bool,
    pub acceptable_pass: bool,
}

// run_eval's failure dict, with the prompt cut to the preview the printed report uses
#[derive(Debug, Clone, PartialEq)]
pub struct FailureRecord {
    pub case: usize,
    pub description: String,
    pub prompt: String,
    pub expected: ComplexityTier,
    pub actual: Tier,
    pub score: f64,
    pub signals: Vec<String>,
    pub acceptable: Option<Vec<ComplexityTier>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Evaluation {
    pub cases: Vec<CaseOutcome>,
    pub passed: usize,
    pub total: usize,
    pub failures: Vec<FailureRecord>,
}

// the source's exact-match count beside its acceptable-tier pass count, never folded together
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accuracy {
    pub exact_matches: usize,
    pub passed: usize,
    pub total: usize,
    pub acceptable_only: Vec<usize>,
}

impl Evaluation {
    pub fn outcome(&self) -> Result<RunOutcome, EvaluationError> {
        RunOutcome::for_report(self.passed, self.total)
    }

    #[must_use]
    pub fn accuracy(&self) -> Accuracy {
        let exact_matches = self.cases.iter().filter(|outcome| outcome.exact).count();
        let acceptable_only = self
            .cases
            .iter()
            .filter(|outcome| !outcome.exact && outcome.acceptable_pass)
            .map(|outcome| outcome.case)
            .collect();
        Accuracy {
            exact_matches,
            passed: self.passed,
            total: self.total,
            acceptable_only,
        }
    }
}

pub fn pinned_corpus() -> Result<Corpus, EvaluationError> {
    let file: CorpusFile =
        serde_json::from_str(CORPUS).map_err(|source| EvaluationError::Corpus { source })?;
    Ok(Corpus {
        attribution: Attribution {
            source: file.source,
            version: file.version,
            commit: file.commit,
        },
        cases: file.cases,
    })
}

pub fn run_pinned() -> Result<Evaluation, EvaluationError> {
    let corpus = pinned_corpus()?;
    run(&corpus.cases)
}

pub fn run(cases: &[EvalCase]) -> Result<Evaluation, EvaluationError> {
    let scorer = pinned_scorer()?;
    let mut outcomes = Vec::with_capacity(cases.len());
    for (number, case) in cases.iter().zip(1_usize..) {
        outcomes.push(outcome_for(&scorer, case, number)?);
    }
    let passed = outcomes
        .iter()
        .filter(|outcome| outcome.exact || outcome.acceptable_pass)
        .count();
    let failures = outcomes
        .iter()
        .filter(|outcome| !outcome.exact && !outcome.acceptable_pass)
        .map(FailureRecord::from)
        .collect();
    let total = outcomes.len();
    Ok(Evaluation {
        cases: outcomes,
        passed,
        total,
        failures,
    })
}

pub fn classify(
    prompt: &str,
    system_prompt: Option<&str>,
) -> Result<ClassificationOutcome, EvaluationError> {
    let scorer = pinned_scorer()?;
    scorer
        .score_and_classify(&PromptInput {
            prompt,
            system_prompt,
        })
        .map_err(|source| EvaluationError::Classification { source })
}

fn pinned_scorer() -> Result<Scorer, EvaluationError> {
    let declared = section::Config::default();
    let config =
        Config::resolve(&declared).map_err(|source| EvaluationError::ScorerConfig { source })?;
    Scorer::new(config).map_err(|source| EvaluationError::ScorerConfig { source })
}

fn outcome_for(
    scorer: &Scorer,
    case: &EvalCase,
    number: usize,
) -> Result<CaseOutcome, EvaluationError> {
    let classification = scorer
        .score_and_classify(&PromptInput {
            prompt: case.prompt.as_str(),
            system_prompt: case.system_prompt.as_deref(),
        })
        .map_err(|source| EvaluationError::Case {
            case: number,
            source,
        })?;
    let actual_name = classification.tier.name();
    let exact = actual_name == case.expected_tier.name();
    let acceptable_pass = case
        .acceptable_tiers
        .as_ref()
        .is_some_and(|tiers| tiers.iter().any(|tier| tier.name() == actual_name));
    Ok(CaseOutcome {
        case: number,
        description: case.description.clone(),
        prompt: case.prompt.clone(),
        expected: case.expected_tier,
        actual: classification.tier,
        score: classification.score,
        signals: classification.signals,
        acceptable: case.acceptable_tiers.clone(),
        exact,
        acceptable_pass,
    })
}

impl From<&CaseOutcome> for FailureRecord {
    fn from(outcome: &CaseOutcome) -> Self {
        Self {
            case: outcome.case,
            description: outcome.description.clone(),
            prompt: preview(&outcome.prompt),
            expected: outcome.expected,
            actual: outcome.actual.clone(),
            score: outcome.score,
            signals: outcome.signals.clone(),
            acceptable: outcome.acceptable.clone(),
        }
    }
}

fn preview(prompt: &str) -> String {
    if prompt.chars().count() <= PROMPT_PREVIEW_CHARS {
        return prompt.to_owned();
    }
    let mut shortened: String = prompt.chars().take(PROMPT_PREVIEW_CHARS).collect();
    shortened.push_str("...");
    shortened
}
