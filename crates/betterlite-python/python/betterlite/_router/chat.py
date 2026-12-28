import json
from collections.abc import Awaitable
from typing import Protocol, TypeAlias

from pydantic import JsonValue

from betterlite._completion.arguments import CallValue
from betterlite._router.calls import Messages, RouterStream
from betterlite._text.stream import ChunkList
from betterlite.types.utils import ModelResponse, ModelResponseStream

_Reply: TypeAlias = ModelResponse | RouterStream


class _ChatRouter(Protocol):
    def completion(self, model: str | None, messages: Messages, **kwargs: CallValue) -> _Reply: ...
    def acompletion(
        self, model: str | None, messages: Messages, **kwargs: CallValue,
    ) -> Awaitable[_Reply]: ...


class _Completions:
    def __init__(self, params: dict[str, CallValue], router: _ChatRouter) -> None:
        self.params = params
        self.router_obj = router

    def arguments(
        self, model: str | None, updates: dict[str, CallValue],
    ) -> tuple[str | None, dict[str, CallValue]]:
        self.params.update(updates)
        forwarded = self.params.copy()
        configured = forwarded.pop("model", None)
        if model is not None:
            return model, forwarded
        match configured:
            case str() | None:
                return configured, forwarded
            case object():
                raise ValueError("The chat model must be a string")


class _SyncCompletions(_Completions):
    def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> _Reply:
        selected, forwarded = self.arguments(model, kwargs)
        return self.router_obj.completion(selected, messages, **forwarded)


class _AsyncCompletions(_Completions):
    async def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> _Reply:
        selected, forwarded = self.arguments(model, kwargs)
        return await self.router_obj.acompletion(selected, messages, **forwarded)


class RouterChat:
    def __init__(self, defaults: dict[str, CallValue], router: _ChatRouter) -> None:
        self.params = defaults
        self.completions: _SyncCompletions | _AsyncCompletions
        if defaults.get("acompletion") is True:
            del defaults["acompletion"]
            self.completions = _AsyncCompletions(defaults, router)
        else:
            self.completions = _SyncCompletions(defaults, router)


class _MockSource(ChunkList):
    def __init__(self, chunk: ModelResponseStream, response: ModelResponse) -> None:
        fields = chunk.model_dump(exclude_none=True)
        fields.setdefault("model", response.model)
        super().__init__([json.dumps(fields)])
        self.response = response

    def hidden_params(self) -> str:
        private: dict[str, JsonValue] | None = self.response.__pydantic_private__
        return "{}" if private is None else json.dumps(private["_hidden_params"])


def chat_result(
    result: ModelResponse | RouterStream, chunk: ModelResponseStream | None,
) -> ModelResponse | RouterStream:
    match result:
        case ModelResponse() if chunk is not None:
            return RouterStream(_MockSource(chunk, result))
        case ModelResponse() | RouterStream():
            return result


def prepare_chat(
    model: str | None, kwargs: dict[str, CallValue], defaults: dict[str, CallValue],
) -> tuple[str, ModelResponseStream | None]:
    if model is None:
        raise ValueError("A model is required for router chat")
    stream = kwargs.get("stream")
    if stream is not None and stream is not True and stream is not False:
        raise ValueError("stream must be a boolean")
    configured = defaults.get("mock_response")
    if "mock_response" in kwargs and kwargs["mock_response"] is not configured:
        return model, None
    match configured:
        case ModelResponseStream() as mock:
            kwargs["mock_response"] = ModelResponse(
                model=mock.model, id=mock.id, created=mock.created,
                choices=[{
                    "index": choice.index, "finish_reason": choice.finish_reason,
                    "message": {"role": "assistant", "content": choice.delta.content},
                } for choice in mock.choices],
            )
            if stream is True:
                # The native mock accepts a structured response only on its non-streaming path.
                kwargs["stream"] = False
                return model, mock
        case Exception() as failure:
            kwargs["mock_response"] = failure
        case object():
            pass
    return model, None
