import asyncio
from collections.abc import Mapping
from typing import Annotated, Literal, Protocol
from unittest import mock

from litellm.proxy._types import UserAPIKeyAuth
from litellm.router_strategy.adaptive_router.adaptive_router import AdaptiveRouter
from litellm.router_strategy.adaptive_router.hooks import AdaptiveRouterPostCallHook
from litellm.router_strategy.adaptive_router.update_queue import AdaptiveRouterUpdateQueue
from litellm.types.router import AdaptiveRouterConfig, AdaptiveRouterPreferences, RequestType
from pydantic import Field, JsonValue
from typing_extensions import override

from probes.protocol import Millis, Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class Message(Strict):
    role: str
    content: JsonValue = None
    is_error: bool = False


class FunctionInput(Strict):
    name: str
    arguments: str


class ToolCallInput(Strict):
    id: str
    type: str
    function: FunctionInput


class ResponseInput(Strict):
    content: str | None = None
    tool_calls: list[ToolCallInput] = Field(default_factory=list)


class SuccessStep(Strict):
    kind: Literal["success"]
    at_millis: Millis
    litellm_params: JsonValue = None
    messages: list[Message] = Field(default_factory=list)
    response: ResponseInput | None = None


class FailureStep(Strict):
    kind: Literal["failure"]
    at_millis: Millis
    litellm_params: JsonValue = None
    messages: list[Message] = Field(default_factory=list)
    response: ResponseInput | None = None
    response_status: int | None = None
    exception_status: int | None = None


class HeadersStep(Strict):
    kind: Literal["headers"]
    metadata: JsonValue = None


class BulkStep(Strict):
    kind: Literal["bulk"]
    at_millis: Millis
    prefix: str
    count: int
    model_name: str
    request_type: str


Step = Annotated[SuccessStep | FailureStep | HeadersStep | BulkStep, Field(discriminator="kind")]


class DeltaRow(Strict):
    request_type: str
    model_name: str
    d_alpha: str
    d_beta: str


class SessionRow(Strict):
    session_id: str
    router_name: str
    model_name: str
    classified_type: str
    misalignment_count: int
    stagnation_count: int
    disengagement_count: int
    satisfaction_count: int
    failure_count: int
    loop_count: int
    exhaustion_count: int
    turn_count: int
    last_processed_turn: int
    clean_credit_awarded: bool
    terminal_status: int | None


class RecordOutput(Strict):
    kind: Literal["record"]
    state_deltas: list[DeltaRow]
    sessions: list[SessionRow]


class HeadersOutput(Strict):
    kind: Literal["headers"]
    headers: dict[str, str] | None


class BulkOutput(Strict):
    kind: Literal["bulk"]


class Output(Strict):
    steps: list[RecordOutput | HeadersOutput | BulkOutput]


class RecordingQueue(AdaptiveRouterUpdateQueue):
    deltas: list[DeltaRow]
    sessions: list[SessionRow]

    def __init__(self) -> None:
        super().__init__()
        self.deltas = []
        self.sessions = []

    @override
    async def add_state_delta(
        self,
        router_name: str,
        request_type: str,
        model_name: str,
        delta_alpha: float,
        delta_beta: float,
    ) -> None:
        self.deltas.append(
            DeltaRow(
                request_type=request_type,
                model_name=model_name,
                d_alpha=f"{delta_alpha:.6f}",
                d_beta=f"{delta_beta:.6f}",
            )
        )
        await super().add_state_delta(router_name, request_type, model_name, delta_alpha, delta_beta)

    @override
    async def add_session_state(
        self,
        session_id: str,
        router_name: str,
        model_name: str,
        state_dict: Mapping[str, object],
    ) -> None:
        self.sessions.append(SessionRow.model_validate(state_dict))
        await super().add_session_state(session_id, router_name, model_name, state_dict)


class RecordHook(Protocol):
    async def async_log_success_event(
        self, kwargs: dict[str, object], response_obj: object, start_time: float, end_time: float
    ) -> None: ...

    async def async_log_failure_event(
        self, kwargs: dict[str, object], response_obj: object, start_time: float, end_time: float
    ) -> None: ...


class ExceptionStatus:
    status_code: int

    def __init__(self, status_code: int) -> None:
        self.status_code = status_code


def message_payload(message: Message) -> dict[str, object]:
    return {"role": message.role, "content": message.content, "is_error": message.is_error}


def tool_call_payload(call: ToolCallInput) -> dict[str, object]:
    return {
        "id": call.id,
        "type": call.type,
        "function": {"name": call.function.name, "arguments": call.function.arguments},
    }


def response_object(response: ResponseInput | None) -> object:
    if response is None:
        return None
    message: dict[str, object] = {
        "content": response.content,
        "tool_calls": [tool_call_payload(call) for call in response.tool_calls],
    }
    return {"choices": [{"message": message}]}


def new_router(router_name: str, available_models: list[str]) -> AdaptiveRouter:
    preferences = {
        model: AdaptiveRouterPreferences(quality_tier=2, strengths=[]) for model in available_models
    }
    costs = dict.fromkeys(available_models, 0.0)
    return AdaptiveRouter(
        router_name=router_name,
        config=AdaptiveRouterConfig(available_models=available_models),
        model_to_prefs=preferences,
        model_to_cost=costs,
    )


async def record_success(hook: RecordHook, queue: RecordingQueue, step: SuccessStep) -> RecordOutput:
    before_deltas = len(queue.deltas)
    before_sessions = len(queue.sessions)
    kwargs: dict[str, object] = {
        "messages": [message_payload(message) for message in step.messages],
        "litellm_params": step.litellm_params,
    }
    with mock.patch("time.time", return_value=step.at_millis / 1000):
        await hook.async_log_success_event(
            kwargs=kwargs, response_obj=response_object(step.response), start_time=0.0, end_time=0.0
        )
    return RecordOutput(
        kind="record",
        state_deltas=queue.deltas[before_deltas:],
        sessions=queue.sessions[before_sessions:],
    )


async def record_failure(hook: RecordHook, queue: RecordingQueue, step: FailureStep) -> RecordOutput:
    before_deltas = len(queue.deltas)
    before_sessions = len(queue.sessions)
    kwargs: dict[str, object] = {
        "messages": [message_payload(message) for message in step.messages],
        "litellm_params": step.litellm_params,
        "response_status": step.response_status,
        "exception": ExceptionStatus(step.exception_status) if step.exception_status is not None else None,
    }
    with mock.patch("time.time", return_value=step.at_millis / 1000):
        await hook.async_log_failure_event(
            kwargs=kwargs, response_obj=response_object(step.response), start_time=0.0, end_time=0.0
        )
    return RecordOutput(
        kind="record",
        state_deltas=queue.deltas[before_deltas:],
        sessions=queue.sessions[before_sessions:],
    )


async def record_headers(step: HeadersStep) -> HeadersOutput:
    hook = AdaptiveRouterPostCallHook(new_router("probe", []))
    data: dict[str, object] = {"metadata": step.metadata}
    headers = await hook.async_post_call_response_headers_hook(
        data=data, user_api_key_dict=UserAPIKeyAuth(), response=None
    )
    return HeadersOutput(kind="headers", headers=headers)


async def execute(router_name: str, available_models: list[str], steps: list[Step]) -> Output:
    router = new_router(router_name, available_models)
    queue = RecordingQueue()
    router.queue = queue
    hook = AdaptiveRouterPostCallHook(router)
    record_hook: RecordHook = hook
    outputs: list[RecordOutput | HeadersOutput | BulkOutput] = []
    for step in steps:
        match step:
            case SuccessStep():
                outputs.append(await record_success(record_hook, queue, step))
            case FailureStep():
                outputs.append(await record_failure(record_hook, queue, step))
            case HeadersStep():
                outputs.append(await record_headers(step))
            case BulkStep():
                with mock.patch("time.time", return_value=step.at_millis / 1000):
                    for index in range(step.count):
                        _ = router.get_or_create_session_state(
                            f"{step.prefix}{index}", step.model_name, RequestType(step.request_type)
                        )
                outputs.append(BulkOutput(kind="bulk"))
    return Output(steps=outputs)


class AdaptiveFeedback(Operation):
    router_name: str
    available_models: list[str]
    steps: list[Step]

    @override
    def run(self) -> Output:
        return asyncio.run(execute(self.router_name, self.available_models, self.steps))
