import io
from contextlib import redirect_stdout
from importlib.resources import files
from typing import Final, Literal

from litellm.router import Router
from litellm.router_strategy.complexity_router.complexity_router import ComplexityRouter
from litellm.router_strategy.complexity_router.evals.eval_complexity_router import (
    EVAL_CASES,
    EvalCase,
    run_eval,
)
from litellm.router_strategy.complexity_router.fuse_presets import get_fuse_presets
from litellm.types.proxy.public_endpoints.public_endpoints import AutoRouterPresetRecord
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false
# LiteLLM's run_eval returns a bare failure dict, which strict mode types as partially unknown
# pyright: reportUnknownVariableType=false

Function = Literal["classifications", "accuracy", "report", "classify", "presets", "preset", "fuse_catalog"]

PRESET_RESOURCE: Final = ("proxy", "public_endpoints", "autorouter_presets.json")


class ClassificationOutput(Strict):
    tier: str
    score: str
    signals: list[str]


class CaseRecord(Strict):
    case: int
    description: str
    prompt: str
    expected: str
    actual: str
    score: str
    signals: list[str]
    acceptable: list[str] | None
    exact: bool
    acceptable_pass: bool


class AccuracyOutput(Strict):
    exact_matches: int
    passed: int
    total: int
    acceptable_only: list[int]


class FailureRecord(Strict):
    case: int
    description: str
    prompt: str
    expected: str
    actual: str
    score: float
    signals: list[str]
    acceptable: list[str] | None


class FailureOutput(Strict):
    case: int
    description: str
    prompt: str
    expected: str
    actual: str
    score: str
    signals: list[str]
    acceptable: list[str] | None


class ReportOutput(Strict):
    passed: int
    total: int
    failures: list[FailureOutput]


class Output(Strict):
    cases: list[CaseRecord] | None = None
    accuracy: AccuracyOutput | None = None
    report: ReportOutput | None = None
    classification: ClassificationOutput | None = None
    presets: dict[str, dict[str, JsonValue]] | None = None
    preset: dict[str, JsonValue] | None = None
    fuse_catalog: dict[str, JsonValue] | None = None


REPORT_READER: Final = TypeAdapter(tuple[int, int, list[FailureRecord]])
PRESET_READER: Final = TypeAdapter(dict[str, AutoRouterPresetRecord])
JSON_READER: Final = TypeAdapter(dict[str, JsonValue])


def require(value: str | None, name: str) -> str:
    if value is None:
        raise ProbeError("invalid_request", f"{name} is required for this function")
    return value


def case_record(number: int, case: EvalCase, router: ComplexityRouter) -> CaseRecord:
    tier, score, signals = router.classify(case.prompt, case.system_prompt)
    acceptable: list[str] | None = None
    if case.acceptable_tiers is not None:
        acceptable = [item.value for item in case.acceptable_tiers]
    return CaseRecord(
        case=number,
        description=case.description,
        prompt=case.prompt,
        expected=case.expected_tier.value,
        actual=tier.value,
        score=f"{score:.6f}",
        signals=signals,
        acceptable=acceptable,
        exact=tier == case.expected_tier,
        acceptable_pass=case.acceptable_tiers is not None and tier in case.acceptable_tiers,
    )


def classifications() -> list[CaseRecord]:
    router = ComplexityRouter(model_name="eval-router", litellm_router_instance=Router())
    return [case_record(number, case, router) for number, case in enumerate(EVAL_CASES, 1)]


def accuracy() -> AccuracyOutput:
    records = classifications()
    exact_matches = sum(1 for record in records if record.exact)
    acceptable_only = [record.case for record in records if not record.exact and record.acceptable_pass]
    passed = sum(1 for record in records if record.exact or record.acceptable_pass)
    return AccuracyOutput(
        exact_matches=exact_matches, passed=passed, total=len(records), acceptable_only=acceptable_only
    )


def report() -> ReportOutput:
    with redirect_stdout(io.StringIO()):
        passed, total, failures = REPORT_READER.validate_python(run_eval())
    return ReportOutput(
        passed=passed,
        total=total,
        failures=[
            FailureOutput(
                case=failure.case,
                description=failure.description,
                prompt=failure.prompt,
                expected=failure.expected,
                actual=failure.actual,
                score=f"{failure.score:.3f}",
                signals=failure.signals,
                acceptable=failure.acceptable,
            )
            for failure in failures
        ],
    )


def classify(prompt: str, system_prompt: str | None) -> ClassificationOutput:
    router = ComplexityRouter(model_name="eval-router", litellm_router_instance=Router())
    tier, score, signals = router.classify(prompt, system_prompt)
    return ClassificationOutput(tier=tier.value, score=f"{score:.6f}", signals=signals)


def preset_catalog() -> dict[str, dict[str, JsonValue]]:
    resource = files("litellm").joinpath(*PRESET_RESOURCE)
    records = PRESET_READER.validate_json(resource.read_text(encoding="utf-8"))
    return {name: JSON_READER.validate_json(record.model_dump_json()) for name, record in records.items()}


def fuse_catalog() -> dict[str, JsonValue]:
    dumped = get_fuse_presets().model_dump_json()
    return JSON_READER.validate_json(dumped)


class ComplexityEvaluation(Operation):
    function: Function
    prompt: str | None = None
    system_prompt: str | None = None
    preset_id: str | None = None

    @override
    def run(self) -> Output:
        output = Output()
        match self.function:
            case "classifications":
                output = Output(cases=classifications())
            case "accuracy":
                output = Output(accuracy=accuracy())
            case "report":
                output = Output(report=report())
            case "classify":
                output = Output(classification=classify(require(self.prompt, "prompt"), self.system_prompt))
            case "presets":
                output = Output(presets=preset_catalog())
            case "preset":
                output = Output(preset=preset_catalog().get(require(self.preset_id, "preset_id")))
            case "fuse_catalog":
                output = Output(fuse_catalog=fuse_catalog())
        return output
