from typing import Final, TypeAlias

from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict

from betterlite._native import NativeResponsesStream
from betterlite._responses.stream import BaseResponsesAPIStreamingIterator
from betterlite.types.responses.api_response import ResponsesAPIResponse

HIDDEN_PARAMS_KEY: Final = "custom_llm_provider"


# ast-grep-ignore: no-long-names - LiteLLM's own name for the responses answer
ResponsesAnswer: TypeAlias = ResponsesAPIResponse | BaseResponsesAPIStreamingIterator


class HiddenParams(TypedDict, total=False):
    custom_llm_provider: str


class ResponseEnvelope(TypedDict):
    response: JsonValue
    hidden_params: NotRequired[HiddenParams]


ENVELOPE: Final[TypeAdapter[ResponseEnvelope]] = TypeAdapter(ResponseEnvelope)
RESPONSE: Final[TypeAdapter[ResponsesAPIResponse]] = TypeAdapter(ResponsesAPIResponse)


# The body and the provider stamp LiteLLM leaves on it (responses/main.py L1442-L1449)
def response_answer(text: str) -> ResponsesAPIResponse:
    envelope = ENVELOPE.validate_json(text)
    response = RESPONSE.validate_python(envelope["response"])
    hidden = envelope.get("hidden_params")
    if hidden is not None:
        stamp_provider(response, hidden)
    return response


def stamp_provider(response: ResponsesAPIResponse, hidden: HiddenParams) -> None:
    provider = hidden.get(HIDDEN_PARAMS_KEY)
    if provider is not None:
        response._hidden_params[HIDDEN_PARAMS_KEY] = provider  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1442-L1449


# The (kind, value) pair the native session answers: a body as JSON text, or the stream to iterate
def answer(kind: str, value: str | NativeResponsesStream) -> ResponsesAnswer:
    match kind, value:
        case "response", str() as text:
            return response_answer(text)
        case "stream", NativeResponsesStream() as stream:
            return BaseResponsesAPIStreamingIterator(stream)
        case object(), object():
            raise RuntimeError(f"responses answered an unknown result {kind!r}")
