from collections.abc import Mapping
from copy import deepcopy
from typing import Final, Protocol, runtime_checkable

from pydantic import JsonValue
from typing_extensions import override

from betterlite._completion.arguments import (
    CallValue,
    is_response_format_class,
    timeout_value,
)
from betterlite._completion.completion import MODEL
from betterlite._completion.stream import CompletionOutcome
from betterlite._native import NativeRouter
from betterlite._router import calls
from betterlite._router.calls import Messages, RouterStream
from betterlite._router.endpoint_table import logit_bias_value
from betterlite.types.utils import ModelResponse, ModelResponseStream

__all__ = ["RouterCalls", "RouterChat", "native_defaults"]

_PYTHON_MOCK: Final = "_betterlite_router_mock"


@runtime_checkable
class _MockStatus(Protocol):
    @property
    def status_code(self) -> int: ...


def _wire_stream(mock: ModelResponseStream) -> JsonValue:
    header = mock.model_dump(exclude_none=True, exclude={"choices", "object"})
    deltas: list[JsonValue] = [
        {"index": choice.index, "delta": choice.delta.model_dump(exclude_none=True)}
        for choice in mock.choices
    ]
    terminal: list[JsonValue] = [
        {
            "index": choice.index, "delta": {},
            "finish_reason": "stop" if choice.finish_reason is None else choice.finish_reason,
        }
        for choice in mock.choices
    ]
    choices: list[JsonValue] = [
        {
            "index": choice.index, "finish_reason": "stop",
            "message": {"role": "assistant", "content": choice.delta.model_dump().get("content")},
        }
        for choice in mock.choices
    ]
    return {_PYTHON_MOCK: {
        "kind": "reply",
        "body": {**header, "object": "chat.completion", "choices": choices},
        "chunks": [
            {**header, "object": "chat.completion.chunk", "choices": deltas},
            {**header, "object": "chat.completion.chunk", "choices": terminal},
        ],
    }}


def _wire_mock(mock: CallValue) -> CallValue:
    if is_response_format_class(mock):
        raise ValueError("mock_response must be an instance")
    match mock:
        case ModelResponseStream():
            return _wire_stream(mock)
        case Exception() as error:
            status = 500
            match error:
                case _MockStatus():
                    status = error.status_code
                case Exception():
                    pass
            return {_PYTHON_MOCK: {"kind": "failure", "status": status, "message": str(error)}}
        case object():
            return mock


def native_defaults(
    params: Mapping[str, CallValue] | None, stream_default: float | None,
) -> dict[str, CallValue] | None:
    defaults = {} if params is None else dict(params)
    if stream_default is not None:
        # Generic dispatch checks this level after request and deployment stream deadlines.
        defaults["stream_timeout"] = stream_default
    if "mock_response" in defaults:
        defaults["mock_response"] = _wire_mock(defaults["mock_response"])
    return defaults if defaults or params is not None else None


def _copy_params(params: Mapping[str, CallValue]) -> dict[str, CallValue]:
    copied: dict[str, CallValue] = {}
    for name, value in params.items():
        if is_response_format_class(value):
            copied[name] = value
            continue
        match value:
            case Exception() if name == "mock_response":
                # SDK exceptions can require keyword-only arguments to reconstruct.
                copied[name] = value
            case object():
                copied[name] = deepcopy(value)
    return copied


def _encode_call_controls(kwargs: dict[str, CallValue]) -> None:
    if (bias := kwargs.get("logit_bias")) is not None:
        kwargs["logit_bias"] = logit_bias_value(bias)
    if (request_timeout := kwargs.get("request_timeout")) is not None:
        if kwargs.get("timeout") is None:
            kwargs["timeout"] = request_timeout
        kwargs["request_timeout"] = timeout_value(request_timeout)


class RouterCalls(calls.RouterCalls):
    def __init__(
        self, native_router: NativeRouter, defaults: Mapping[str, CallValue] | None = None,
    ) -> None:
        super().__init__(native_router)
        self.default_litellm_params: dict[str, CallValue] = (
            {} if defaults is None else _copy_params(defaults)
        )
        self.chat = RouterChat(self, self.default_litellm_params)

    def _prepare_call(self, kwargs: dict[str, CallValue]) -> None:
        for key in ("client", "shared_session", "logger_fn"):
            if (value := self.default_litellm_params.get(key)) is not None:
                kwargs.setdefault(key, value)
        _encode_call_controls(kwargs)

        if "mock_response" in kwargs:
            kwargs["mock_response"] = _wire_mock(kwargs["mock_response"])

    @override
    def completion(
        self, model: str, messages: Messages, **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        self._prepare_call(kwargs)
        return super().completion(model, messages, **kwargs)

    @override
    async def acompletion(
        self, model: str, messages: Messages,
        stream: bool = False,
        **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        self._prepare_call(kwargs)
        return await super().acompletion(model, messages, stream=stream, **kwargs)


class _ChatCalls:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        self.router_obj = router
        self.params = params

    def _arguments(
        self, model: str | None, overrides: dict[str, CallValue],
    ) -> tuple[str, dict[str, CallValue]]:
        self.params.update(overrides)
        arguments = self.params.copy()
        configured = arguments.pop("model", None)
        selected = model or MODEL.validate_python(configured)
        if selected is None:
            raise ValueError("A model is required for router chat")
        return selected, arguments


class _Completions(_ChatCalls):
    def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> CompletionOutcome:
        selected, params = self._arguments(model, kwargs)
        return self.router_obj.completion(selected, messages, **params)


class _AsyncCompletions(_ChatCalls):
    async def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> CompletionOutcome:
        selected, params = self._arguments(model, kwargs)
        params.pop("stream", None)
        stream = self.params.get("stream")
        if stream is None:
            stream = False
        if stream is not True and stream is not False:
            raise ValueError("stream must be a boolean")
        return await self.router_obj.acompletion(selected, messages, stream=stream, **params)


class RouterChat:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        # Chat and completions share Python values. Only the native request needs JSON.
        self.params = params
        self.completions: _Completions | _AsyncCompletions
        if params.get("acompletion") is True:
            del params["acompletion"]
            self.completions = _AsyncCompletions(router, params)
        else:
            self.completions = _Completions(router, params)
