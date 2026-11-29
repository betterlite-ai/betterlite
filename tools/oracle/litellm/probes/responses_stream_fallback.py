import asyncio
import warnings
from collections.abc import Callable, Coroutine
from typing import Annotated, Final, Literal, Protocol, final, runtime_checkable
from unittest.mock import patch

from litellm.exceptions import MidStreamFallbackError, RateLimitError
from litellm.router import Router
from litellm.router_utils.add_retry_fallback_headers import (
    get_fallback_error_info,
    get_hidden_params_dict,
)
from litellm.types.llms.openai import (
    OutputTextDeltaEvent,
    ResponseAPIUsage,
    ResponseCompletedEvent,
    ResponseCreatedEvent,
    ResponsesAPIResponse,
    ResponsesAPIStreamEvents,
)
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

PROVIDER: Final = "openai"
API_KEY: Final = "sk-probe"
EXCLUDED: Final = ("original_function", "litellm_trace_id")
JSON_OBJECT: Final = TypeAdapter(dict[str, JsonValue])
# the pinned Router leaves _aresponses_streaming_iterator unannotated, so the probe binds the class entry
STREAM_ENTRY: Final[Callable[..., Coroutine[object, object, object]]] = TypeAdapter(
    Callable[..., Coroutine[object, object, object]]
).validate_python(Router.__dict__["_aresponses_streaming_iterator"])


class UsageSpec(Strict):
    input_tokens: int
    output_tokens: int
    total_tokens: int


class UsageCounts(Strict):
    input_tokens: int
    output_tokens: int
    total_tokens: int


class CreatedStep(Strict):
    kind: Literal["created"]
    response_id: str


class CompletedStep(Strict):
    kind: Literal["completed"]
    response_id: str
    usage: UsageSpec | None = None


class DeltaStep(Strict):
    kind: Literal["delta"]
    delta: str


class FailureStep(Strict):
    kind: Literal["failure"]
    message: str
    generated_content: str = ""
    is_pre_first_chunk: bool = False


Step = Annotated[CreatedStep | CompletedStep | DeltaStep | FailureStep, Field(discriminator="kind")]


class Stream(Strict):
    hidden: dict[str, JsonValue] = Field(default_factory=dict)
    steps: list[Step] = Field(default_factory=list)


class EventField(Strict):
    kind: str
    response_id: str | None
    delta: str | None
    usage: UsageCounts | None
    hidden: dict[str, JsonValue]


class ErrorInfo(Strict):
    type: str
    code: str | None


class Failure(Strict):
    status_code: int
    generated_content: str
    is_pre_first_chunk: bool
    model: str
    provider: str


class Launch(Strict):
    model_group: str
    fallbacks: JsonValue
    context_window_fallbacks: JsonValue
    content_policy_fallbacks: JsonValue
    include_fallback_errors: bool
    disable_fallbacks: bool
    body: dict[str, JsonValue]
    failure: Failure


class WrapperField(Strict):
    model: str
    provider: str | None
    hidden_params: dict[str, JsonValue]
    adopted: bool
    completed_response_id: str | None


class Output(Strict):
    events: list[EventField]
    error: ErrorInfo | None
    closes: list[str]
    launches: list[Launch]
    wrapper: WrapperField


class Call(Strict):
    disable_fallbacks: bool
    fallbacks: JsonValue
    context_window_fallbacks: JsonValue
    content_policy_fallbacks: JsonValue
    model_group: str
    args: tuple[object, ...]
    kwargs: dict[str, object]
    include_fallback_errors: bool


@runtime_checkable
class ResponsesWrapper(Protocol):
    model: str
    custom_llm_provider: str | None
    fallback_headers_adopted: bool
    completed_response: object
    _hidden_params: dict[str, object]

    def __aiter__(self) -> "ResponsesWrapper": ...

    async def __anext__(self) -> object: ...

    async def aclose(self) -> None: ...


class ResponsesStreamFallback(Operation):
    model: str
    input: str
    primary: Stream
    fallback: Stream

    @override
    def run(self) -> Output:
        # LiteLLM's response models warn while they build; neither side compares warnings
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            return asyncio.run(Scenario(self).execute())


def stream_failure(step: FailureStep, model: str) -> MidStreamFallbackError:
    error = RateLimitError(message=step.message, llm_provider=PROVIDER, model=model)
    return MidStreamFallbackError(
        message=str(error),
        model=model,
        llm_provider=PROVIDER,
        original_exception=error,
        generated_content=step.generated_content,
        is_pre_first_chunk=step.is_pre_first_chunk,
    )


def make_response(response_id: str, usage: UsageSpec | None) -> ResponsesAPIResponse:
    counts = (
        None
        if usage is None
        else ResponseAPIUsage(
            input_tokens=usage.input_tokens,
            output_tokens=usage.output_tokens,
            total_tokens=usage.total_tokens,
        )
    )
    return ResponsesAPIResponse(id=response_id, created_at=1, output=[], usage=counts)


def make_event(step: CreatedStep | CompletedStep | DeltaStep) -> object:
    if isinstance(step, CreatedStep):
        return ResponseCreatedEvent(
            type=ResponsesAPIStreamEvents.RESPONSE_CREATED,
            response=make_response(step.response_id, None),
        )
    if isinstance(step, CompletedStep):
        return ResponseCompletedEvent(
            type=ResponsesAPIStreamEvents.RESPONSE_COMPLETED,
            response=make_response(step.response_id, step.usage),
        )
    return OutputTextDeltaEvent(
        type=ResponsesAPIStreamEvents.OUTPUT_TEXT_DELTA,
        item_id="item-1",
        output_index=0,
        content_index=0,
        delta=step.delta,
    )


def usage_field(usage: ResponseAPIUsage | None) -> UsageCounts | None:
    if usage is None:
        return None
    return UsageCounts(
        input_tokens=usage.input_tokens,
        output_tokens=usage.output_tokens,
        total_tokens=usage.total_tokens,
    )


def event_field(item: object) -> EventField:
    hidden = JSON_OBJECT.validate_python(get_hidden_params_dict(item))
    if isinstance(item, OutputTextDeltaEvent):
        return EventField(kind=item.type.value, response_id=None, delta=item.delta, usage=None, hidden=hidden)
    if isinstance(item, (ResponseCreatedEvent, ResponseCompletedEvent)):
        return EventField(
            kind=item.type.value,
            response_id=item.response.id,
            delta=None,
            usage=usage_field(item.response.usage),
            hidden=hidden,
        )
    raise ProbeError("invalid_request", "the responses stream yielded an unexpected item")


def error_info(raised: Exception) -> ErrorInfo:
    found = get_fallback_error_info(raised)
    return ErrorInfo(type=found["type"], code=found["code"])


def launch_of(call: Call, error: MidStreamFallbackError) -> Launch:
    body = JSON_OBJECT.validate_python({key: value for key, value in call.kwargs.items() if key not in EXCLUDED})
    return Launch(
        model_group=call.model_group,
        fallbacks=call.fallbacks,
        context_window_fallbacks=call.context_window_fallbacks,
        content_policy_fallbacks=call.content_policy_fallbacks,
        include_fallback_errors=call.include_fallback_errors,
        disable_fallbacks=call.disable_fallbacks,
        body=body,
        failure=Failure(
            status_code=error.status_code,
            generated_content=error.generated_content,
            is_pre_first_chunk=error.is_pre_first_chunk,
            model=error.model,
            provider=error.llm_provider,
        ),
    )


def wrapper_of(wrapper: ResponsesWrapper) -> WrapperField:
    reported = wrapper.completed_response
    completed_response_id = reported.response.id if isinstance(reported, ResponseCompletedEvent) else None
    return WrapperField(
        model=wrapper.model,
        provider=wrapper.custom_llm_provider,
        hidden_params=JSON_OBJECT.validate_python(get_hidden_params_dict(wrapper)),
        adopted=wrapper.fallback_headers_adopted,
        completed_response_id=completed_response_id,
    )


@final
class Scripted:
    def __init__(self, model: str, stream: Stream, log: list[str], name: str) -> None:
        self._hidden_params: dict[str, JsonValue] = dict(stream.hidden)
        self._steps = list(stream.steps)
        self.completed_response: object = None
        self.model = model
        self.custom_llm_provider = PROVIDER
        self.log = log
        self.name = name

    def __aiter__(self) -> "Scripted":
        return self

    async def __anext__(self) -> object:
        if not self._steps:
            raise StopAsyncIteration
        step = self._steps.pop(0)
        if isinstance(step, FailureStep):
            raise stream_failure(step, self.model)
        event = make_event(step)
        if isinstance(event, ResponseCompletedEvent):
            self.completed_response = event
        return event

    async def aclose(self) -> None:
        self.log.append(self.name)


@final
class Scenario:
    def __init__(self, operation: ResponsesStreamFallback) -> None:
        self.operation = operation
        self.log: list[str] = []
        self.launches: list[Launch] = []
        self.events: list[EventField] = []
        self.error: ErrorInfo | None = None
        self.fallback_response: Scripted | None = None

    def router(self) -> Router:
        model = self.operation.model
        model_list: list[dict[str, object]] = [
            {
                "model_name": model,
                "litellm_params": {"model": f"openai/{model}", "api_key": API_KEY},
                "model_info": {"id": "probe"},
            }
        ]
        return Router(model_list=model_list)

    async def record_common_utils(self, **kwargs: object) -> object:
        call = Call.model_validate({key: value for key, value in kwargs.items() if key != "e"})
        raised = kwargs.get("e")
        if not isinstance(raised, MidStreamFallbackError):
            raise ProbeError("invalid_request", "the fallback walk ran without a mid-stream error")
        self.launches.append(launch_of(call, raised))
        return self.fallback_response

    async def drain(self, wrapper: ResponsesWrapper) -> None:
        try:
            async for item in wrapper:
                self.events.append(event_field(item))
        except RateLimitError as raised:
            self.error = error_info(raised)

    async def execute(self) -> Output:
        model = self.operation.model
        router = self.router()
        primary = Scripted(model, self.operation.primary, self.log, "primary")
        self.fallback_response = Scripted(model, self.operation.fallback, self.log, "fallback")
        kwargs: dict[str, object] = {
            "model": model,
            "input": self.operation.input,
            "litellm_metadata": {"model_group": model, "model_group_alias": None},
        }
        with patch.object(router, "async_function_with_fallbacks_common_utils", self.record_common_utils):
            wrapper = await STREAM_ENTRY(router, response=primary, initial_kwargs=kwargs)
            if not isinstance(wrapper, ResponsesWrapper):
                raise ProbeError("invalid_request", "the responses stream wrapper is not fallback-aware")
            await self.drain(wrapper)
            _closed: object = await wrapper.aclose()
            found = wrapper_of(wrapper)
        return Output(
            events=self.events,
            error=self.error,
            closes=list(self.log),
            launches=self.launches,
            wrapper=found,
        )
