import asyncio
import json
from collections.abc import Mapping, Sequence
from datetime import datetime
from decimal import Decimal
from typing import Final, Literal, Protocol, TypeAlias, TypedDict

import litellm
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.integrations.shadow_eval_logger import (
    ActiveShadowEvalJob,
    GuardrailRequestSnapshot,
    ShadowEvalLogger,
)
from litellm.router import Router
from litellm.types.router import RouterModelGroupAliasItem
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

litellm.suppress_debug_info = True

JOBS_CACHE_KEY: Final = "shadow_eval:active_jobs"

JSON_VALUE: Final = TypeAdapter(JsonValue)


class JobInput(TypedDict):
    target_type: str
    target_id: str
    id: str
    router_name: str
    arm_router_names: list[str]
    models: list[str]
    direction: Literal["forward", "reverse"]
    baseline_model: str | None
    shadow_percentage: float
    judge_model: str
    max_turns: int
    max_budget: float | None
    ends_at: str
    attempts: int
    spend: float


class SnapshotInput(TypedDict):
    body: dict[str, JsonValue]
    metadata: dict[str, JsonValue]


class Input(TypedDict):
    call_details: dict[str, JsonValue]
    payload: dict[str, JsonValue]
    response: dict[str, JsonValue]
    message_logging_redacted: bool
    snapshot: SnapshotInput | None
    jobs: list[JobInput]
    model_group_alias: dict[str, str | RouterModelGroupAliasItem] | None
    in_flight: int
    job_starts: dict[str, int]


INPUT: Final = TypeAdapter(Input)

JobsByTarget: TypeAlias = dict[tuple[str, str], tuple[ActiveShadowEvalJob, ...]]


class JobRow(TypedDict):
    id: str
    router_name: str
    router_names: tuple[str, ...]
    models: frozenset[str]
    direction: Literal["forward", "reverse"]
    baseline_model: str | None
    shadow_percentage: float
    judge_model: str
    max_turns: int
    max_budget: float | None
    ends_at: datetime
    attempts: int
    spend: float


class JobView(TypedDict):
    id: str
    router_name: str
    arm_router_names: list[str]
    models: list[str]
    direction: Literal["forward", "reverse"]
    baseline_model: str | None
    shadow_percentage: float
    judge_model: str
    max_turns: int
    max_budget: str | None
    ends_at: str
    attempts: int
    spend: str


JOB_ROW: Final = TypeAdapter(JobRow)


def money(value: float) -> str:
    amount = Decimal(repr(value))
    return format(amount.normalize(), "f")


def money_or_null(value: float | None) -> str | None:
    if value is None:
        return None
    return money(value)


def job_json(job: ActiveShadowEvalJob) -> JsonValue:
    row = JOB_ROW.validate_json(job.model_dump_json())
    arm_router_names = list(row["router_names"])
    if not arm_router_names:
        arm_router_names = [row["router_name"]]
    view = JobView(
        id=row["id"],
        router_name=row["router_name"],
        arm_router_names=arm_router_names,
        models=sorted(row["models"]),
        direction=row["direction"],
        baseline_model=row["baseline_model"],
        shadow_percentage=row["shadow_percentage"],
        judge_model=row["judge_model"],
        max_turns=row["max_turns"],
        max_budget=money_or_null(row["max_budget"]),
        ends_at=row["ends_at"].strftime("%Y-%m-%dT%H:%M:%SZ"),
        attempts=row["attempts"],
        spend=money(row["spend"]),
    )
    return JSON_VALUE.validate_python(view)


def active_job(job: JobInput) -> ActiveShadowEvalJob:
    fields = dict(job)
    fields["router_names"] = tuple(job["arm_router_names"])
    return ActiveShadowEvalJob.model_validate(fields)


def jobs_by_target(jobs: list[JobInput]) -> JobsByTarget:
    grouped: dict[tuple[str, str], list[ActiveShadowEvalJob]] = {}
    for job in jobs:
        target = (job["target_type"], job["target_id"])
        grouped.setdefault(target, []).append(active_job(job))
    return {target: tuple(group) for target, group in grouped.items()}


class PreloadedJobsCache(InMemoryCache):
    def __init__(self, jobs: list[JobInput]) -> None:
        super().__init__()
        self._jobs = jobs_by_target(jobs)

    @override
    def get_cache(self, key: str, **_kwargs: JsonValue) -> JobsByTarget | None:
        if key != JOBS_CACHE_KEY:
            return None
        return self._jobs


class RouterProvider:
    def __init__(
        self, alias: dict[str, str | RouterModelGroupAliasItem] | None
    ) -> None:
        self.router: Router | None = None if alias is None else Router(
            model_list=[], model_group_alias=alias
        )

    def __call__(self) -> Router | None:
        return self.router


class NoPrisma:
    def __call__(self) -> None:
        return None


class FunnelSink(Protocol):
    def record(self, job_id: str, stage: str) -> None: ...


class FunnelRecorder(FunnelSink):
    def __init__(self) -> None:
        self.events: list[list[str]] = []

    @override
    def record(self, job_id: str, stage: str) -> None:
        self.events.append([job_id, stage])


class RecordingShadowEvalLogger(ShadowEvalLogger):
    def __init__(
        self, call: Input, funnel: FunnelRecorder, starts: dict[str, int]
    ) -> None:
        super().__init__(
            router_provider=RouterProvider(call["model_group_alias"]),
            prisma_provider=NoPrisma(),
            jobs_cache=PreloadedJobsCache(call["jobs"]),
            funnel_recorder=funnel.record,
        )
        self.calls: list[JsonValue] = []
        self._inflight_shadow_tasks = call["in_flight"]
        self._job_starts = starts

    @override
    async def _run_shadow_eval(
        self,
        job: ActiveShadowEvalJob,
        request_id: str,
        messages: Sequence[Mapping[str, object]],  # ast-grep-ignore: no-loose-types
        real_text: str,
        real_model: str,
        real_cost: float,
        real_classifier_cost: float,
        real_cache_hit: bool,
        control_tier: str | None,
        shadow_params: Mapping[str, object],  # ast-grep-ignore: no-loose-types
        parent_metadata: Mapping[str, object],  # ast-grep-ignore: no-loose-types
    ) -> None:
        recorded: dict[str, JsonValue] = {}
        recorded["job"] = job_json(job)
        recorded["request_id"] = request_id
        recorded["messages"] = JSON_VALUE.validate_json(
            json.dumps(messages, default=dict)
        )
        recorded["real_text"] = real_text
        recorded["real_model"] = real_model
        recorded["real_cost"] = money(real_cost)
        recorded["real_classifier_cost"] = money(real_classifier_cost)
        recorded["real_cache_hit"] = real_cache_hit
        recorded["control_tier"] = control_tier
        recorded["shadow_params"] = JSON_VALUE.validate_json(
            json.dumps(shadow_params, default=dict)
        )
        recorded["parent_metadata"] = JSON_VALUE.validate_json(
            json.dumps(parent_metadata, default=dict)
        )
        self.calls.append(JSON_VALUE.validate_python(recorded))


def snapshot_of(snapshot: SnapshotInput | None) -> GuardrailRequestSnapshot | None:
    if snapshot is None:
        return None
    return GuardrailRequestSnapshot.capture(snapshot["body"], snapshot["metadata"])


async def settle() -> None:
    # the recorded pipeline is a coroutine without a blocking await, so one loop turn runs it
    await asyncio.sleep(0)
    await asyncio.sleep(0)


async def evaluate(call: Input) -> JsonValue:
    funnel = FunnelRecorder()
    starts = dict(call["job_starts"])
    logger = RecordingShadowEvalLogger(call, funnel, starts)
    kwargs: dict[str, JsonValue] = dict(call["call_details"])
    kwargs["standard_logging_object"] = call["payload"]
    previous = litellm.turn_off_message_logging
    litellm.turn_off_message_logging = call["message_logging_redacted"]
    try:
        await logger.async_log_success_event(
            kwargs,
            call["response"],
            None,
            None,
            guardrail_snapshot=snapshot_of(call["snapshot"]),
        )
        await settle()
    finally:
        litellm.turn_off_message_logging = previous
    output: dict[str, JsonValue] = {}
    output["funnel"] = JSON_VALUE.validate_json(json.dumps(funnel.events))
    output["scheduled"] = JSON_VALUE.validate_json(json.dumps(logger.calls))
    output["job_starts"] = JSON_VALUE.validate_json(json.dumps(starts))
    return JSON_VALUE.validate_python(output)


def run(input_value: JsonValue) -> JsonValue:
    call = INPUT.validate_python(input_value)
    return asyncio.run(evaluate(call))
