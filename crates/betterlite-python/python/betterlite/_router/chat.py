import json

from pydantic import JsonValue

from betterlite._completion.arguments import CallValue
from betterlite._completion.classes import Chat, Router
from betterlite._router.calls import RouterStream
from betterlite._router.settings import call_values
from betterlite._text.stream import ChunkList
from betterlite.types.utils import ModelResponse, ModelResponseStream


def router_chat(defaults: dict[str, CallValue], router: Router) -> Chat:
    params = call_values({key: value for key, value in defaults.items() if key != "timeout"})
    dict[str, CallValue].update(params, timeout=defaults["timeout"])
    chat = Chat(params, router_obj=router)
    if defaults.get("acompletion") is True:
        del defaults["acompletion"]
    return chat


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
    if "mock_response" in kwargs:
        return model, None
    match defaults:
        case {"mock_response": ModelResponseStream() as mock}:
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
        case {"mock_response": Exception() as failure}:
            kwargs["mock_response"] = failure
        case object():
            pass
    return model, None
