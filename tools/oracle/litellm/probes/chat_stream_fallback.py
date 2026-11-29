import asyncio
import contextlib
import datetime as dt
import warnings
from collections.abc import Callable, Coroutine
from typing import Annotated, Final, Literal, final
from unittest.mock import patch

from litellm.exceptions import InternalServerError, MidStreamFallbackError, RateLimitError
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.router import FallbackAwareStreamWrapper, Router
from litellm.router_utils.add_retry_fallback_headers import get_fallback_error_info, get_hidden_params_dict
from litellm.types.utils import (
    ChatCompletionDeltaToolCall,
    Delta,
    Function,
    ModelResponseStream,
    StreamingChoices,
    Usage,
)
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

PROVIDER: Final = "openai"
API_KEY: Final = "sk-probe"
MESSAGES: Final[list[dict[str, str]]] = [{"role": "user", "content": "hi"}]
EXCLUDED: Final = ("original_function", "litellm_trace_id")
JSON_OBJECT: Final = TypeAdapter(dict[str, JsonValue])
ERROR_TYPES: Final[dict[str, type[RateLimitError] | type[InternalServerError]]] = {
    "rate_limit": RateLimitError,
    "internal_server": InternalServerError,
}
# the pinned Router leaves _acompletion_streaming_iterator unannotated, so the probe binds the class entry
STREAM_ENTRY: Final[Callable[..., Coroutine[object, object, object]]] = TypeAdapter(
    Callable[..., Coroutine[object, object, object]]
).validate_python(Router.__dict__["_acompletion_streaming_iterator"])


class UsageSpec(Strict):
    prompt_tokens: int
    completion_tokens: int
    total_tokens: int


class ChunkStep(Strict):
    kind: Literal["chunk"]
    role: str | None = None
    content: str | None = None
    tool_arguments: str | None = None
    usage: UsageSpec | None = None


class FailureStep(Strict):
    kind: Literal["failure"]
    error: Literal["rate_limit", "internal_server"]
    message: str
    generated_content: str = ""
    is_pre_first_chunk: bool = False


Step = Annotated[ChunkStep | FailureStep, Field(discriminator="kind")]


class Stream(Strict):
    hidden: dict[str, JsonValue] = Field(default_factory=dict)
    headers: dict[str, JsonValue] | None = None
    steps: list[Step] = Field(default_factory=list)


class UsageCounts(Strict):
    prompt_tokens: int
    completion_tokens: int
    total_tokens: int


class ChunkEvent(Strict):
    role: str | None
    content: str | None
    tool_arguments: str | None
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


class Wrapper(Strict):
    provider: str | None
    hidden_params: dict[str, JsonValue]
    adopted: bool
    response_headers: dict[str, JsonValue] | None


class Output(Strict):
    events: list[ChunkEvent]
    error: ErrorInfo | None
    closes: list[str]
    launches: list[Launch]
    wrapper: Wrapper


class Call(Strict):
    disable_fallbacks: bool
    fallbacks: JsonValue
    context_window_fallbacks: JsonValue
    content_policy_fallbacks: JsonValue
    model_group: str
    args: tuple[object, ...]
    kwargs: dict[str, object]
    include_fallback_errors: bool


class ChatStreamFallback(Operation):
    model: str
    primary: Stream
    fallback: Stream
    takes: int | None = None

    @override
    def run(self) -> Output:
        # LiteLLM's stream models warn while they build; neither side compares warnings
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            return asyncio.run(Scenario(self).execute())


def stream_failure(step: FailureStep, model: str) -> Exception:
    error = ERROR_TYPES[step.error](message=step.message, llm_provider=PROVIDER, model=model)
    return MidStreamFallbackError(
        message=str(error),
        model=model,
        llm_provider=PROVIDER,
        original_exception=error,
        generated_content=step.generated_content,
        is_pre_first_chunk=step.is_pre_first_chunk,
    )


def make_chunk(step: ChunkStep, model: str) -> ModelResponseStream:
    tool_calls: list[ChatCompletionDeltaToolCall] | None = (
        None
        if step.tool_arguments is None
        else [
            ChatCompletionDeltaToolCall(
                id="call-1",
                type="function",
                index=0,
                function=Function(name="lookup", arguments=step.tool_arguments),
            )
        ]
    )
    delta = Delta(role=step.role, content=step.content, tool_calls=tool_calls)
    if step.usage is None:
        return ModelResponseStream(id="chatcmpl-probe", choices=[StreamingChoices(index=0, delta=delta)], model=model)
    usage = Usage(
        prompt_tokens=step.usage.prompt_tokens,
        completion_tokens=step.usage.completion_tokens,
        total_tokens=step.usage.total_tokens,
    )
    return ModelResponseStream(
        id="chatcmpl-probe",
        choices=[StreamingChoices(index=0, delta=delta)],
        model=model,
        usage=usage,
    )


@final
class Scripted:
    def __init__(self, model: str, stream: Stream, log: list[str], name: str) -> None:
        self._hidden_params = dict(stream.hidden)
        self._response_headers = stream.headers
        self._steps = list(stream.steps)
        self.chunks: list[ModelResponseStream] = []
        self.model = model
        self.custom_llm_provider = PROVIDER
        self.logging_obj = Logging(
            model=model,
            messages=MESSAGES,
            stream=True,
            call_type="acompletion",
            start_time=dt.datetime.now(dt.UTC),
            litellm_call_id="b311-probe",
            function_id="b311-probe",
        )
        self.log = log
        self.name = name

    def __aiter__(self) -> "Scripted":
        return self

    async def __anext__(self) -> ModelResponseStream:
        if not self._steps:
            raise StopAsyncIteration
        step = self._steps.pop(0)
        if isinstance(step, FailureStep):
            raise stream_failure(step, self.model)
        chunk = make_chunk(step, self.model)
        self.chunks.append(chunk)
        return chunk

    async def aclose(self) -> None:
        self.log.append(self.name)


def tool_arguments(delta: Delta) -> str | None:
    calls = delta.tool_calls
    if not calls:
        return None
    first = calls[0]
    return first.function.arguments if isinstance(first, ChatCompletionDeltaToolCall) else None


def chunk_event(item: ModelResponseStream) -> ChunkEvent:
    delta = item.choices[0].delta
    reported: object = getattr(item, "usage", None)
    counts = None
    if isinstance(reported, Usage):
        counts = UsageCounts(
            prompt_tokens=reported.prompt_tokens,
            completion_tokens=reported.completion_tokens,
            total_tokens=reported.total_tokens,
        )
    return ChunkEvent(
        role=delta.role,
        content=delta.content,
        tool_arguments=tool_arguments(delta),
        usage=counts,
        hidden=JSON_OBJECT.validate_python(get_hidden_params_dict(item)),
    )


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


def wrapper_of(wrapper: FallbackAwareStreamWrapper) -> Wrapper:
    reported: object = getattr(wrapper, "_response_headers", None)
    headers = None if reported is None else JSON_OBJECT.validate_python(reported)
    return Wrapper(
        provider=wrapper.custom_llm_provider,
        hidden_params=JSON_OBJECT.validate_python(get_hidden_params_dict(wrapper)),
        adopted=wrapper.fallback_headers_adopted,
        response_headers=headers,
    )


@final
class Scenario:
    def __init__(self, operation: ChatStreamFallback) -> None:
        self.operation = operation
        self.log: list[str] = []
        self.launches: list[Launch] = []
        self.events: list[ChunkEvent] = []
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

    async def release(self) -> None:
        self.log.append("slot")

    async def drain(self, wrapper: FallbackAwareStreamWrapper) -> None:
        takes = self.operation.takes
        try:
            async for item in wrapper:
                self.events.append(chunk_event(item))
                if takes is not None and len(self.events) >= takes:
                    return
        except (RateLimitError, InternalServerError) as raised:
            self.error = error_info(raised)

    async def execute(self) -> Output:
        model = self.operation.model
        router = self.router()
        primary = Scripted(model, self.operation.primary, self.log, "primary")
        self.fallback_response = Scripted(model, self.operation.fallback, self.log, "fallback")
        kwargs: dict[str, object] = {
            "model": model,
            "metadata": {"model_group": model, "model_group_alias": None},
        }
        slot = contextlib.AsyncExitStack()
        _hold: object = slot.push_async_callback(self.release)
        with patch.object(router, "async_function_with_fallbacks_common_utils", self.record_common_utils):
            wrapper = await STREAM_ENTRY(
                router,
                model_response=primary,
                messages=MESSAGES,
                initial_kwargs=kwargs,
                deployment_slot=slot,
            )
            if not isinstance(wrapper, FallbackAwareStreamWrapper):
                raise ProbeError("invalid_request", "the stream wrapper is not fallback-aware")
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
