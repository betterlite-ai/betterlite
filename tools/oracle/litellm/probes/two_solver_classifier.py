import asyncio
import json
from typing import Annotated, Final, Literal, TypeVar
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router.capability_classifier import extract_classifier_json
from litellm.router_strategy.complexity_router.complexity_router import ClassificationOutcome, ComplexityRouter
from litellm.router_strategy.complexity_router.fuse_presets import resolve_fuse_profile
from litellm.router_strategy.complexity_router.llm_v2 import (
    LLMV2Calibration,
    LLMV2Config,
    LLMV2ProbabilityCalibration,
    LLMV2Verdict,
    llm_v2_response_format,
)
from pydantic import BaseModel, Field, JsonValue, ValidationError
from typing_extensions import override

from probes.llm_classifier import JUDGE_MODEL, FakeResponse
from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

Mode = Literal["json_schema", "json_object"]
Function = Literal["response_format", "system_prompt", "evaluate", "validate_config", "classify"]
Cause = Literal["llm_v2_classifier", "llm_v2_fallback"]
T = TypeVar("T")

MAX_PADDED_BYTES: Final = 2_097_152


class TextReply(Strict):
    kind: Literal["text"]
    content: str


class PaddedReply(Strict):
    kind: Literal["padded"]
    content: str
    pad: str
    pad_len: int


Reply = Annotated[TextReply | PaddedReply, Field(discriminator="kind")]


class ProbabilityInput(Strict):
    slope: str
    intercept: str


class CalibrationInput(Strict):
    version: str
    prompt_version: str
    efficient: ProbabilityInput
    capable: ProbabilityInput


class ConfigInput(Strict):
    efficient_tier: str | None = None
    capable_tier: str | None = None
    efficient_profile: str | None = None
    capable_profile: str | None = None
    harness: str | None = None
    efficient_profile_preset: str | None = None
    capable_profile_preset: str | None = None
    harness_preset: str | None = None
    max_quality_gap: str | None = None
    max_output_tokens: int | None = None
    response_format: Mode | None = None
    calibration: CalibrationInput | None = None


class RoutedDecision(Strict):
    kind: Literal["routed"]
    tier: str
    use_efficient: bool
    efficient: str
    capable: str
    max_quality_gap: str
    calibration_version: str | None
    signals: list[str]
    cause: Cause


class FallbackDecision(Strict):
    kind: Literal["fallback"]
    tier: str
    signals: list[str]
    cause: Cause


class InvalidDecision(Strict):
    kind: Literal["invalid_config"]


DecisionOutcome = Annotated[RoutedDecision | FallbackDecision | InvalidDecision, Field(discriminator="kind")]


class ValidConfig(Strict):
    kind: Literal["valid"]
    efficient_tier: str
    capable_tier: str
    max_quality_gap: str
    max_output_tokens: int
    response_format: Mode
    calibration_version: str | None
    profile_texts: list[str]


class InvalidConfig(Strict):
    kind: Literal["invalid"]


ConfigOutcome = Annotated[ValidConfig | InvalidConfig, Field(discriminator="kind")]


class Task(Strict):
    prompt: str
    encrypted_task: dict[str, JsonValue] | None = None
    cost: str | None = None
    timeout: bool = False


class Call(BaseModel):
    leg: Literal["chat", "native"]
    model: str
    messages: list[dict[str, JsonValue]] | None = None
    response_format: dict[str, JsonValue] | None = None
    input_items: list[JsonValue] | None = Field(default=None, validation_alias="input")
    instructions: str | None = None
    text: dict[str, JsonValue] | None = None
    max_tokens: int | None = None
    max_output_tokens: int | None = None
    timeout: int
    stream: bool
    num_retries: int
    disable_fallbacks: bool


class Forecast(Strict):
    efficient_p_solve: str
    capable_p_solve: str
    efficient: str
    capable: str
    max_quality_gap: str
    calibration_version: str | None


class Outcome(Strict):
    tier: str
    signals: list[str]
    cause: str
    classifier_cost: str | None
    forecast: Forecast | None


class Classification(Strict):
    calls: list[Call]
    outcomes: list[Outcome]


class Output(Strict):
    classification: Classification | None = None
    response_format: str | None = None
    system_prompt: str | None = None
    decision: DecisionOutcome | None = None
    config: ConfigOutcome | None = None


def require(value: T | None, name: str) -> T:
    if value is None:
        raise ProbeError("invalid_request", f"{name} is required for this function")
    return value


def parse_float(text: str, name: str) -> float:
    try:
        return float(text)
    except ValueError as error:
        raise ProbeError("invalid_request", f"{name} is not a number: {text}") from error


def reply_content(reply: Reply) -> str:
    if isinstance(reply, TextReply):
        return reply.content
    if not reply.pad or not reply.pad.isascii() or reply.pad_len < 0 or reply.pad_len > MAX_PADDED_BYTES:
        raise ProbeError("invalid_request", "a padded reply needs an ASCII pad and at most 2097152 pad bytes")
    return reply.content + reply.pad * reply.pad_len


def probability(coefficients: ProbabilityInput, prefix: str) -> LLMV2ProbabilityCalibration:
    return LLMV2ProbabilityCalibration.model_validate(
        {
            "slope": parse_float(coefficients.slope, f"{prefix}.slope"),
            "intercept": parse_float(coefficients.intercept, f"{prefix}.intercept"),
        }
    )


def calibration_model(calibration_input: CalibrationInput) -> LLMV2Calibration:
    return LLMV2Calibration.model_validate(
        {
            "version": calibration_input.version,
            "prompt_version": calibration_input.prompt_version,
            "efficient": probability(calibration_input.efficient, "calibration.efficient"),
            "capable": probability(calibration_input.capable, "calibration.capable"),
        }
    )


def text_config_values(config: ConfigInput) -> dict[str, object]:
    values: dict[str, object] = {}
    if config.efficient_tier is not None:
        values["efficient_tier"] = config.efficient_tier
    if config.capable_tier is not None:
        values["capable_tier"] = config.capable_tier
    if config.efficient_profile is not None:
        values["efficient_profile"] = config.efficient_profile
    if config.capable_profile is not None:
        values["capable_profile"] = config.capable_profile
    if config.harness is not None:
        values["harness"] = config.harness
    if config.efficient_profile_preset is not None:
        values["efficient_profile_preset"] = config.efficient_profile_preset
    if config.capable_profile_preset is not None:
        values["capable_profile_preset"] = config.capable_profile_preset
    if config.harness_preset is not None:
        values["harness_preset"] = config.harness_preset
    return values


def llm_v2_config(config: ConfigInput) -> LLMV2Config:
    values = text_config_values(config)
    if config.max_quality_gap is not None:
        values["max_quality_gap"] = parse_float(config.max_quality_gap, "max_quality_gap")
    if config.max_output_tokens is not None:
        values["max_output_tokens"] = config.max_output_tokens
    if config.response_format is not None:
        values["response_format"] = config.response_format
    if config.calibration is not None:
        values["calibration"] = calibration_model(config.calibration)
    return LLMV2Config.model_validate(values)


def rendered_format(mode: Mode) -> str:
    body: object = llm_v2_response_format(mode)
    return json.dumps(body, separators=(",", ":"))


def rendered_prompt(config_input: ConfigInput, efficient_model: str, capable_model: str) -> str:
    try:
        config = llm_v2_config(config_input)
    except ValidationError as error:
        raise ProbeError("invalid_request", str(error)) from error
    return config.system_prompt(efficient_model, capable_model)


def decision_outcome(config: LLMV2Config, content: str) -> RoutedDecision | FallbackDecision:
    try:
        verdict = LLMV2Verdict.model_validate_json(extract_classifier_json(content))
    except ValidationError:
        return FallbackDecision(
            kind="fallback",
            tier=config.capable_tier,
            signals=["llm-v2:fallback-capable"],
            cause="llm_v2_fallback",
        )
    decision = config.classify(verdict)
    use_efficient = decision.use_efficient
    return RoutedDecision(
        kind="routed",
        tier=config.efficient_tier if use_efficient else config.capable_tier,
        use_efficient=use_efficient,
        efficient=f"{decision.efficient:.6f}",
        capable=f"{decision.capable:.6f}",
        max_quality_gap=f"{decision.max_quality_gap:.6f}",
        calibration_version=decision.calibration_version,
        signals=list(decision.signals),
        cause="llm_v2_classifier",
    )


def evaluate(config_input: ConfigInput, reply: Reply) -> DecisionOutcome:
    try:
        config = llm_v2_config(config_input)
    except ValidationError:
        return InvalidDecision(kind="invalid_config")
    return decision_outcome(config, reply_content(reply))


def validate(config_input: ConfigInput) -> ConfigOutcome:
    try:
        checked = llm_v2_config(config_input)
    except ValidationError:
        return InvalidConfig(kind="invalid")
    resolved = (
        resolve_fuse_profile(checked.efficient_profile, checked.efficient_profile_preset, "model"),
        resolve_fuse_profile(checked.capable_profile, checked.capable_profile_preset, "model"),
        resolve_fuse_profile(checked.harness, checked.harness_preset, "harness"),
    )
    texts: list[str] = []
    for text in resolved:
        if text is None:
            return InvalidConfig(kind="invalid")
        texts.append(text)
    version = checked.calibration.version if checked.calibration is not None else None
    return ValidConfig(
        kind="valid",
        efficient_tier=checked.efficient_tier,
        capable_tier=checked.capable_tier,
        max_quality_gap=f"{checked.max_quality_gap:.6f}",
        max_output_tokens=checked.max_output_tokens,
        response_format=checked.response_format,
        calibration_version=version,
        profile_texts=texts,
    )


class Provider:
    def __init__(self, task: Task, reply: Reply | None) -> None:
        self.task: Task = task
        self.reply: Reply | None = reply
        self.calls: list[Call] = []

    def answer(self, call: Call) -> FakeResponse:
        self.calls.append(call)
        if self.task.timeout:
            raise TimeoutError("classifier timeout")
        cost = None if self.task.cost is None else float(self.task.cost)
        return FakeResponse(reply_content(require(self.reply, "reply")), cost)

    async def acompletion(self, **kwargs: object) -> FakeResponse:
        return self.answer(Call.model_validate({"leg": "chat", **kwargs}))

    async def aresponses(self, **kwargs: object) -> FakeResponse:
        return self.answer(Call.model_validate({"leg": "native", **kwargs}))


def recorded(result: ClassificationOutcome) -> Outcome:
    decision = result.llm_v2_forecast
    forecast = None
    if decision is not None:
        forecast = Forecast(
            efficient_p_solve=f"{decision.verdict.forecasts.efficient.p_solve:.6f}",
            capable_p_solve=f"{decision.verdict.forecasts.capable.p_solve:.6f}",
            efficient=f"{decision.efficient:.6f}",
            capable=f"{decision.capable:.6f}",
            max_quality_gap=f"{decision.max_quality_gap:.6f}",
            calibration_version=decision.calibration_version,
        )
    return Outcome(
        tier=result.tier,
        signals=list(result.signals),
        cause=result.cause,
        classifier_cost=None if result.classifier_cost is None else f"{result.classifier_cost:.6f}",
        forecast=forecast,
    )


class ProbeRouter(ComplexityRouter):
    async def drive(self, task: Task) -> list[Outcome]:
        kwargs: dict[str, object] = {}
        if task.encrypted_task is not None:
            kwargs["input"] = [task.encrypted_task]
        return [
            recorded(await self._llm_classifier_outcome(task.prompt, None, kwargs, None))
            for _ in range(2 if task.timeout else 1)
        ]


class TwoSolverClassifier(Operation):
    task: Task | None = None
    function: Function
    mode: Mode | None = None
    reply: Reply | None = None
    config: ConfigInput | None = None
    efficient_model: str | None = None
    capable_model: str | None = None

    @override
    def run(self) -> Output:
        match self.function:
            case "classify":
                return Output(classification=self.classify(require(self.task, "task")))
            case "response_format":
                return Output(response_format=rendered_format(require(self.mode, "mode")))
            case "system_prompt":
                return Output(
                    system_prompt=rendered_prompt(
                        require(self.config, "config"),
                        require(self.efficient_model, "efficient_model"),
                        require(self.capable_model, "capable_model"),
                    )
                )
            case "evaluate":
                return Output(decision=evaluate(require(self.config, "config"), require(self.reply, "reply")))
            case "validate_config":
                return Output(config=validate(require(self.config, "config")))

    def classify(self, task: Task) -> Classification:
        config = llm_v2_config(require(self.config, "config"))
        provider = Provider(task, self.reply)
        client = Router()
        router = ProbeRouter(
            model_name="probe",
            litellm_router_instance=client,
            complexity_router_config={
                "classifier_type": "llm_v2",
                "classifier_llm_config": {"model": JUDGE_MODEL, "timeout_ms": 3000, "circuit_breaker_enabled": True},
                "llm_v2_config": config,
                "tiers": {
                    config.efficient_tier: [require(self.efficient_model, "efficient_model")],
                    config.capable_tier: [require(self.capable_model, "capable_model")],
                },
            },
        )
        with (
            patch.object(client, "acompletion", provider.acompletion),
            patch.object(client, "aresponses", provider.aresponses),
        ):
            outcomes = asyncio.run(router.drive(task))
        return Classification(calls=provider.calls, outcomes=outcomes)
