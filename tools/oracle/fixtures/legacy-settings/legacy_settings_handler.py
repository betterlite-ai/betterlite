from collections.abc import AsyncIterator
from typing import Protocol, TypedDict


class Message(Protocol):
    content: str | None


class Choice(Protocol):
    message: Message


class ChatResponse(Protocol):
    choices: list[Choice]


class EmbeddingResponse(Protocol):
    data: list[dict[str, object]]


class StreamChunk(TypedDict):
    text: str
    is_finished: bool
    finish_reason: str
    usage: None
    index: int
    tool_use: None


def piece(text: str, *, finished: bool) -> StreamChunk:
    reason = "stop" if finished else ""
    return {
        "text": text,
        "is_finished": finished,
        "finish_reason": reason,
        "usage": None,
        "index": 0,
        "tool_use": None,
    }


class LegacySettingsHandler:
    async def acompletion(
        self,
        model: str,
        messages: list[dict[str, object]],
        model_response: ChatResponse,
        **_unused: object,
    ) -> ChatResponse:
        model_response.choices[0].message.content = f"{model} read {len(messages)} messages"
        return model_response

    async def astreaming(
        self,
        model: str,
        messages: list[dict[str, object]],
        **_unused: object,
    ) -> AsyncIterator[StreamChunk]:
        yield piece(f"{model} streamed ", finished=False)
        yield piece(f"{len(messages)} messages", finished=False)
        yield piece("", finished=True)

    async def aembedding(
        self,
        model_response: EmbeddingResponse,
        **_unused: object,
    ) -> EmbeddingResponse:
        model_response.data = [{"object": "embedding", "index": 0, "embedding": [0.25, 0.5]}]
        return model_response


handler = LegacySettingsHandler()
