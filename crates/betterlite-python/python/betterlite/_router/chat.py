import json
from collections.abc import Mapping
from copy import deepcopy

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
from betterlite._text.stream import ChunkList
from betterlite.types.utils import ModelResponse, ModelResponseStream

__all__ = ["RouterCalls", "RouterChat", "native_defaults"]


def native_defaults(
    params: Mapping[str, CallValue] | None, stream_default: float | None,
) -> dict[str, CallValue] | None:
    defaults = {} if params is None else dict(params)
    if stream_default is not None:
        # Generic dispatch checks this level after request and deployment stream deadlines.
        defaults["stream_timeout"] = stream_default
    mock = defaults.get("mock_response")
    if is_response_format_class(mock):
        raise ValueError("Unsupported default_litellm_params.mock_response")
    # Python mocks are consumed by the chat adapter at call time.
    match mock:
        case Exception() | ModelResponseStream():
            del defaults["mock_response"]
        case object():
            pass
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


class _MockChunks(ChunkList, calls.ChatSource):
    @override
    def hidden_params(self) -> str:
        return "{}"


class RouterCalls(calls.RouterCalls):
    def __init__(
        self, native_router: NativeRouter, defaults: Mapping[str, CallValue] | None = None,
    ) -> None:
        super().__init__(native_router)
        self.default_litellm_params: dict[str, CallValue] = (
            {} if defaults is None else _copy_params(defaults)
        )
        self.chat = RouterChat(self, self.default_litellm_params)

    def _apply_defaults(self, model: str, kwargs: dict[str, CallValue]) -> RouterStream | None:
        for key in ("client", "shared_session", "logger_fn"):
            if (value := self.default_litellm_params.get(key)) is not None:
                kwargs.setdefault(key, value)
        _encode_call_controls(kwargs)

        if "mock_response" not in kwargs:
            match self.default_litellm_params.get("mock_response"):
                case (Exception() | ModelResponseStream()) as configured:
                    kwargs["mock_response"] = configured
                case object():
                    pass
        mock = kwargs.get("mock_response")
        if is_response_format_class(mock):
            raise ValueError("mock_response must be an instance")
        match mock:
            case ModelResponseStream() as stream:
                data = stream.model_dump(exclude_none=True)
                data.setdefault("model", model)
                return RouterStream(_MockChunks([json.dumps(data)]))
            case object():
                return None

    @override
    def completion(
        self, model: str, messages: Messages, **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        if (mock := self._apply_defaults(model, kwargs)) is not None:
            return mock
        return super().completion(model, messages, **kwargs)

    @override
    async def acompletion(
        self, model: str, messages: Messages,
        stream: bool = False,
        **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        if (mock := self._apply_defaults(model, kwargs)) is not None:
            return mock
        return await super().acompletion(model, messages, stream=stream, **kwargs)


class _ChatCalls:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        self.router_obj = router
        self.params = params
        self._defaults = _copy_params(params)
        self._explicit: set[str] = set()

    def _arguments(
        self, model: str | None, overrides: dict[str, CallValue],
    ) -> tuple[str, dict[str, CallValue]]:
        self.params.update(overrides)
        self._explicit.update(overrides)
        configured = self.params.get("model")
        selected = model or MODEL.validate_python(configured)
        if selected is None:
            raise ValueError("A model is required for router chat")
        # Constructor defaults already travel in the settings and must not enter routing as kwargs.
        arguments = {
            name: value for name, value in self.params.items()
            if name != "model" and (name in self._explicit or value != self._defaults.get(name))
        }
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
