import asyncio
import json
from collections.abc import Iterator
from http import HTTPStatus
from typing import Final, NamedTuple

import pytest
from completion_server import GOOD_MODEL, STREAM_PARTS, stream_payload
from messages_server import METADATA, RESPONSE, STREAM_BYTES, MessagesServer
from pydantic import JsonValue, ValidationError
from test_native_router_call import RouterServer, prepare_env, router_for
from typing_extensions import override

from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._native import NativeError, NativeRouter
from betterlite._router.calls import ChatSource, MessagesStream, RouterCalls, RouterStream
from betterlite.exceptions import BadRequestError, InternalServerError, RateLimitError
from betterlite.types.utils import Message, ModelResponse, ModelResponseStream

CHAT: Final = "backup-group"
CLAUDE: Final = "claude-group"
PROMPT: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "Hi"}]
FAIL: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "fail"}]
FASTEST: Final = "fastest_response_batch_completion"
RETRIES: Final = 2
LIMIT: Final = 5


class Calls(RouterCalls):
    def __init__(self, native: NativeRouter) -> None:
        self._native_router = native


class Live(NamedTuple):
    router: Calls
    chat_url: str
    messages: MessagesServer


@pytest.fixture
def live(monkeypatch: pytest.MonkeyPatch) -> Iterator[Live]:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        yield Live(Calls(router_for(chat, messages)), chat.url, messages)


def hidden(response: ModelResponse | RouterStream | MessagesStream, field: str) -> JsonValue:
    params = response._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4371
    assert field in params
    return params[field]


def reply(answer: ModelResponse | RouterStream | Exception) -> ModelResponse:
    match answer:
        case ModelResponse():
            return answer
        case RouterStream() | Exception():
            raise AssertionError(f"expected a chat response, got {answer!r}")


def stream_of(answer: ModelResponse | RouterStream) -> RouterStream:
    match answer:
        case RouterStream():
            return answer
        case ModelResponse():
            raise AssertionError("expected streaming chat")


async def call_both(router: Calls) -> tuple[ModelResponse, ModelResponse]:
    sync = router.completion(CHAT, [Message(role="user", content="sync")])
    asynchronous = await router.acompletion(CHAT, PROMPT, priority=0)
    return reply(sync), reply(asynchronous)


def test_calls_in_running_loop(live: Live) -> None:
    sync, asynchronous = asyncio.run(call_both(live.router))
    assert sync.choices[0].message.content == "sync"
    assert asynchronous.choices[0].message.content == "Hi"
    assert hidden(sync, "model_id") == "east"
    assert hidden(asynchronous, "api_base") == live.chat_url
    assert "_hidden_params" not in asynchronous.model_dump()


def test_calls_kwargs(live: Live, caplog: pytest.LogCaptureFixture) -> None:
    result = live.router.completion(CHAT, PROMPT, logger_fn=print, timeout="10", client=None)
    assert reply(result).model == GOOD_MODEL
    assert "logger_fn is not called" in caplog.text
    with pytest.raises(UnsupportedCallArgument, match="client"):
        live.router.completion(CHAT, PROMPT, client=live.messages)
    with pytest.raises(UnsupportedCallArgument, match="shared_session"):
        asyncio.run(live.router.acompletion(CHAT, PROMPT, shared_session=live.messages))
    with pytest.raises(ValidationError):
        live.router.completion(CHAT, PROMPT, unsupported=print)
    with pytest.raises(InternalServerError, match="mock failure"):
        asyncio.run(live.router.acompletion(CHAT, PROMPT, mock_response=ValueError("mock failure")))


def check_chunks(chunks: list[ModelResponseStream]) -> None:
    assert chunks[0].choices[0].delta.role == "assistant"
    assert [part for chunk in chunks if (part := chunk.choices[0].delta.content)] == list(
        STREAM_PARTS
    )
    assert all(chunk.object == "chat.completion.chunk" for chunk in chunks)


def test_streams_blocking(live: Live) -> None:
    stream = stream_of(live.router.completion(CHAT, PROMPT, stream=True))
    assert hidden(stream, "model_id") == "east"
    check_chunks(list(stream))
    assert next(stream, None) is None
    stream.close()


async def collect_chat(router: Calls) -> list[ModelResponseStream]:
    stream = stream_of(await router.acompletion(CHAT, PROMPT, stream=True))
    chunks = [chunk async for chunk in stream]
    assert hidden(stream, "model_id") == "east"
    await stream.aclose()
    assert await anext(stream, None) is None
    return chunks


def test_streams_async(live: Live) -> None:
    check_chunks(asyncio.run(collect_chat(live.router)))


class SwitchingSource(ChatSource):
    def __init__(self) -> None:
        self.model = "primary"
        self.closed = False
        self.chunks = iter(["primary", "fallback"])

    @override
    def hidden_params(self) -> str:
        return json.dumps({"model_id": self.model})

    @override
    def next_chunk(self) -> str | None:
        model = next(self.chunks, None)
        if model is None:
            return None
        self.model = model
        return json.dumps(stream_payload(model, model, None))

    @override
    async def anext_chunk(self) -> str | None:
        return self.next_chunk()

    @override
    def close(self) -> None:
        self.closed = True

    @override
    async def aclose(self) -> None:
        self.close()


def test_streams_fallback() -> None:
    source = SwitchingSource()
    stream = RouterStream(source)
    assert hidden(stream, "model_id") == "primary"
    assert next(stream).model == "primary"
    assert next(stream).model == "fallback"
    assert hidden(stream, "model_id") == "fallback"
    source.model = "replacement"
    assert hidden(stream, "model_id") == "replacement"
    assert list(stream) == []
    stream.close()
    assert source.closed


async def follow_fallback(stream: RouterStream) -> list[JsonValue]:
    return [hidden(stream, "model_id") async for _chunk in stream]


def test_streams_async_fallback() -> None:
    stream = RouterStream(SwitchingSource())
    assert asyncio.run(follow_fallback(stream)) == ["primary", "fallback"]


def test_messages_response(live: Live) -> None:
    answer = asyncio.run(
        live.router.anthropic_messages(
            model=CLAUDE, messages=PROMPT, max_tokens=32, metadata=METADATA
        )
    )
    match answer:
        case dict():
            assert answer["id"] == RESPONSE["id"]
            assert answer["content"] == RESPONSE["content"]
        case MessagesStream() | bytes():
            pytest.fail("expected the messages response dict")
    (call,) = live.messages.calls
    assert call["body"]["metadata"] == METADATA


async def read_messages(live: Live) -> bytes:
    answer = await live.router.anthropic_messages(CLAUDE, PROMPT, stream=True, max_tokens=32)
    match answer:
        case MessagesStream():
            assert hidden(answer, "api_base") == live.messages.url
            frames = [frame async for frame in answer]
            assert await anext(answer, None) is None
            await answer.aclose()
            return b"".join(frames)
        case dict() | bytes():
            raise AssertionError("expected the messages byte stream")


def test_messages_streams(live: Live) -> None:
    assert asyncio.run(read_messages(live)) == STREAM_BYTES


def test_errors_provider(live: Live) -> None:
    with pytest.raises(BadRequestError) as sync:
        live.router.completion(CHAT, FAIL)
    assert sync.value.status_code == HTTPStatus.BAD_REQUEST
    with pytest.raises(BadRequestError) as asynchronous:
        asyncio.run(live.router.acompletion(CHAT, FAIL))
    assert asynchronous.value.status_code == HTTPStatus.BAD_REQUEST
    assert type(asynchronous.value.__cause__).__name__ == "NativeError"


def test_errors_batch(live: Live) -> None:
    last = Message(role="user", content="last")
    first, failure, third = asyncio.run(
        live.router.abatch_completion_one_model_multiple_requests(CHAT, [PROMPT, FAIL, [last]])
    )
    assert reply(first).choices[0].message.content == "Hi"
    assert hidden(reply(first), "model_id") == "east"
    match failure:
        case BadRequestError():
            assert failure.status_code == HTTPStatus.BAD_REQUEST
        case ModelResponse() | Exception():
            pytest.fail("expected a BadRequestError in the second slot")
    assert reply(third).choices[0].message.content == "last"
    assert asyncio.run(live.router.abatch_completion_one_model_multiple_requests(CHAT, [])) == []


def test_errors_batch_stream(live: Live) -> None:
    (item,) = asyncio.run(
        live.router.abatch_completion_one_model_multiple_requests(CHAT, [PROMPT], stream=True)
    )
    assert type(item).__name__ == "ValueError"
    assert "stream" in str(item)


def test_calls_fastest(live: Live) -> None:
    result = asyncio.run(
        live.router.abatch_completion_fastest_response(f"missing, {CHAT}", PROMPT)
    )
    winner = reply(result)
    assert winner.choices[0].message.content == "Hi"
    assert hidden(winner, FASTEST) is True


async def fastest_stream(router: Calls) -> list[ModelResponseStream]:
    result = await router.abatch_completion_fastest_response(
        [CHAT, "gpt-group"], PROMPT, stream=True
    )
    stream = stream_of(result)
    assert hidden(stream, FASTEST) is True
    return [chunk async for chunk in stream]


def test_streams_fastest(live: Live) -> None:
    check_chunks(asyncio.run(fastest_stream(live.router)))


def test_errors_fastest(live: Live) -> None:
    with pytest.raises(Exception, match="All tasks failed") as raised:
        asyncio.run(live.router.abatch_completion_fastest_response("gpt-group,backup-group", FAIL))
    assert raised.type is Exception


class BrokenSource(SwitchingSource):
    @override
    def next_chunk(self) -> str | None:
        payload: dict[str, JsonValue] = {
            "type": "RateLimitError",
            "message": "slow down",
            "model": CHAT,
            "llm_provider": "openai",
            "status_code": HTTPStatus.TOO_MANY_REQUESTS,
            "num_retries": RETRIES,
            "max_retries": LIMIT,
        }
        raise NativeError(json.dumps(payload))


def test_errors_streams() -> None:
    with pytest.raises(RateLimitError, match="slow down") as caught:
        next(RouterStream(BrokenSource()))
    assert caught.value.model == CHAT
    assert caught.value.num_retries == RETRIES
    assert caught.value.max_retries == LIMIT
    with pytest.raises(RateLimitError) as asynchronous:
        asyncio.run(RouterStream(BrokenSource()).__anext__())
    assert asynchronous.value.num_retries == RETRIES
    assert asynchronous.value.max_retries == LIMIT
