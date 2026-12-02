import asyncio
import warnings
from collections.abc import Callable, Coroutine
from typing import Annotated, Final, Literal, Protocol, final, runtime_checkable
from unittest.mock import patch

from litellm.exceptions import (
    APIError,
    ContentPolicyViolationError,
    MidStreamFallbackError,
    RateLimitError,
)
from litellm.router import Router
from litellm.router_utils.add_retry_fallback_headers import (
    get_fallback_error_info,
    get_hidden_params_dict,
)
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

PROVIDER: Final = "anthropic"
API_KEY: Final = "sk-probe"
EXCLUDED: Final = ("original_function", "litellm_trace_id")
JSON_OBJECT: Final = TypeAdapter(dict[str, JsonValue])
# the pinned Router leaves _aanthropic_messages_streaming_iterator unannotated, so the probe binds the class entry
STREAM_ENTRY: Final[Callable[..., Coroutine[object, object, object]]] = TypeAdapter(
    Callable[..., Coroutine[object, object, object]]
).validate_python(Router.__dict__["_aanthropic_messages_streaming_iterator"])


class DataStep(Strict):
    kind: Literal["data"]
    data: str


class FailureStep(Strict):
    kind: Literal["failure"]
    message: str
    generated_content: str = ""
    is_pre_first_chunk: bool = False


Step = Annotated[DataStep | FailureStep, Field(discriminator="kind")]


class Stream(Strict):
    hidden: dict[str, JsonValue] = Field(default_factory=dict)
    model: str | None = None
    steps: list[Step] = Field(default_factory=list)


class ErrorInfo(Strict):
    type: str
    code: str | None


class Launch(Strict):
    model_group: str
    body: dict[str, JsonValue]
    status_code: int
    generated_content: str
    is_pre_first_chunk: bool


class WrapperField(Strict):
    model: str | None
    hidden_params: dict[str, JsonValue]
    adopted: bool


class Output(Strict):
    events: list[str]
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
class MessagesWrapper(Protocol):
    model: str | None
    fallback_headers_adopted: bool

    def __aiter__(self) -> "MessagesWrapper": ...

    async def __anext__(self) -> bytes: ...

    async def aclose(self) -> None: ...


class NativeStreamFallback(Operation):
    model: str
    input: str
    can_fall_back: bool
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


def launch_of(call: Call, raised: MidStreamFallbackError | ContentPolicyViolationError) -> Launch:
    body = JSON_OBJECT.validate_python({key: value for key, value in call.kwargs.items() if key not in EXCLUDED})
    generated = raised.generated_content if isinstance(raised, MidStreamFallbackError) else ""
    pre_first = raised.is_pre_first_chunk if isinstance(raised, MidStreamFallbackError) else False
    return Launch(
        model_group=call.model_group,
        body=body,
        status_code=int(raised.status_code),
        generated_content=generated,
        is_pre_first_chunk=pre_first,
    )


@final
class Scripted:
    def __init__(self, model: str, stream: Stream, log: list[str], name: str) -> None:
        self._hidden_params: dict[str, JsonValue] = dict(stream.hidden)
        self._steps = list(stream.steps)
        self.model = model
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
        return step.data.encode()

    async def aclose(self) -> None:
        self.log.append(self.name)


@final
class Scenario:
    def __init__(self, operation: NativeStreamFallback) -> None:
        self.operation = operation
        self.log: list[str] = []
        self.launches: list[Launch] = []
        self.events: list[str] = []
        self.error: ErrorInfo | None = None
        self.fallback_response: Scripted | None = None

    def router(self) -> Router:
        model = self.operation.model
        model_list: list[dict[str, object]] = [
            {
                "model_name": model,
                "litellm_params": {"model": f"anthropic/{model}", "api_key": API_KEY},
                "model_info": {"id": "probe"},
            }
        ]
        return Router(model_list=model_list)

    async def record_common_utils(self, **kwargs: object) -> object:
        call = Call.model_validate({key: value for key, value in kwargs.items() if key != "e"})
        raised = kwargs.get("e")
        if not isinstance(raised, (MidStreamFallbackError, ContentPolicyViolationError)):
            raise ProbeError("invalid_request", "the fallback walk ran without a stream failure")
        self.launches.append(launch_of(call, raised))
        return self.fallback_response

    async def drain(self, wrapper: MessagesWrapper) -> None:
        try:
            async for chunk in wrapper:
                self.events.append(chunk.decode())
        except (RateLimitError, APIError, ContentPolicyViolationError) as raised:
            found = get_fallback_error_info(raised)
            self.error = ErrorInfo(type=found["type"], code=found["code"])

    async def execute(self) -> Output:
        model = self.operation.model
        router = self.router()
        primary_model = self.operation.primary.model if self.operation.primary.model is not None else model
        primary = Scripted(primary_model, self.operation.primary, self.log, "primary")
        fallback = self.operation.fallback
        fallback_model = fallback.model if fallback.model is not None else model
        self.fallback_response = Scripted(fallback_model, fallback, self.log, "fallback")
        kwargs: dict[str, object] = {
            "model": model,
            "messages": [{"role": "user", "content": self.operation.input}],
            "litellm_metadata": {"model_group": model, "model_group_alias": None},
        }
        if self.operation.can_fall_back:
            kwargs["fallbacks"] = ["probe-fallback"]
        with patch.object(router, "async_function_with_fallbacks_common_utils", self.record_common_utils):
            wrapper = await STREAM_ENTRY(router, response=primary, initial_kwargs=kwargs)
            if not isinstance(wrapper, MessagesWrapper):
                raise ProbeError("invalid_request", "the messages stream wrapper is not fallback-aware")
            await self.drain(wrapper)
            _closed: object = await wrapper.aclose()
            found = WrapperField(
                model=wrapper.model,
                hidden_params=JSON_OBJECT.validate_python(get_hidden_params_dict(wrapper)),
                adopted=wrapper.fallback_headers_adopted,
            )
        return Output(events=self.events, error=self.error, closes=self.log, launches=self.launches, wrapper=found)
