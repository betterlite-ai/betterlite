import asyncio
import json
from collections.abc import Iterator
from typing import TypedDict

import pytest
from completion_server import GOOD_KEY, GOOD_MODEL, RATE_LIMITED_KEY, CompletionServer
from messages_server import MESSAGES_PATH, MODEL, MessagesServer
from proxy_client_support import RecordingServer
from pydantic import JsonValue, TypeAdapter

from betterlite import _native

FIRST = "gpt-4o-mini"
REQUEST = '{"model":"group","messages":[{"role":"user","content":"hello"}]}'
EXHAUSTED = "No deployments available for selected model"


class Answer(TypedDict):
    model: str


class Failure(TypedDict):
    message: str


ANSWER: TypeAdapter[Answer] = TypeAdapter(Answer)
FAILURE: TypeAdapter[Failure] = TypeAdapter(Failure)
TEXT: TypeAdapter[str] = TypeAdapter(str)


@pytest.fixture(autouse=False)
def provider(monkeypatch: pytest.MonkeyPatch) -> Iterator[CompletionServer]:
    with CompletionServer() as server:
        monkeypatch.setenv("OPENAI_API_BASE", server.url)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        yield server


def deployment(
    base: str, model: str, key: str, order: int, *, vendor: str = "openai"
) -> dict[str, JsonValue]:
    params: dict[str, JsonValue] = {
        "model": f"{vendor}/{model}",
        "api_base": base,
        "api_key": key,
        "order": order,
    }
    return {"model_name": "group", "model_info": {"id": model}, "litellm_params": params}


def configured(
    server: CompletionServer, *, disabled: bool = False, second_key: str = GOOD_KEY
) -> _native.NativeRouter:
    settings: dict[str, JsonValue] = {
        "model_list": [
            deployment(server.url, FIRST, RATE_LIMITED_KEY, 1),
            deployment(server.url, GOOD_MODEL, second_key, 2),
        ],
        "num_retries": 1,
        "cooldown_time": 60,
        "disable_cooldowns": disabled,
    }
    return _native.NativeRouter(json.dumps(settings), _native.NativeToolCalls())


async def retry_then_repeat(server: CompletionServer, router: _native.NativeRouter) -> None:
    result = await router.acompletion(REQUEST)
    assert ANSWER.validate_json(TEXT.validate_python(result))["model"] == GOOD_MODEL
    assert [call["body"].get("model") for call in server.calls] == [FIRST, GOOD_MODEL]
    for _ in range(10):
        reply = await router.acompletion(REQUEST)
        assert ANSWER.validate_json(TEXT.validate_python(reply))["model"] == GOOD_MODEL
    models = [call["body"].get("model") for call in server.calls]
    assert models == [FIRST, *([GOOD_MODEL] * 11)]


def test_retry_cools_first(provider: CompletionServer) -> None:
    router = configured(provider)
    asyncio.run(retry_then_repeat(provider, router))


async def repeat_messages(router: _native.NativeRouter) -> None:
    prompt = '{"model":"group","max_tokens":32,"messages":[{"role":"user","content":"Hi"}]}'
    for _ in range(11):
        reply = await router.anthropic_messages(prompt)
        assert ANSWER.validate_json(TEXT.validate_python(reply))["model"] == MODEL


def test_messages_cooldown(monkeypatch: pytest.MonkeyPatch) -> None:
    with RecordingServer() as first, MessagesServer() as second:
        monkeypatch.setenv("ANTHROPIC_API_BASE", second.url)
        monkeypatch.setenv("ANTHROPIC_API_KEY", GOOD_KEY)
        first.reply(429, '{"type":"error","error":{"type":"rate_limit_error","message":"busy"}}')
        settings: dict[str, JsonValue] = {
            "model_list": [
                deployment(
                    first.url, "claude-3-5-haiku-20241022", RATE_LIMITED_KEY, 1, vendor="anthropic"
                ),
                deployment(second.url, MODEL, GOOD_KEY, 2, vendor="anthropic"),
            ],
            "num_retries": 1,
            "cooldown_time": 60,
        }
        router = _native.NativeRouter(json.dumps(settings), _native.NativeToolCalls())
        asyncio.run(repeat_messages(router))
        assert [request.path for request in first.requests] == [MESSAGES_PATH]
        assert [call["path"] for call in second.calls] == [MESSAGES_PATH] * 11


def test_disabled_keeps_first(provider: CompletionServer) -> None:
    router = configured(provider, disabled=True)
    for _ in range(3):
        before = len(provider.calls)
        router.completion(REQUEST)
        assert provider.calls[before]["body"].get("model") == FIRST


def test_no_live_deployment(provider: CompletionServer) -> None:
    router = configured(provider, second_key=RATE_LIMITED_KEY)
    with pytest.raises(_native.NativeError):
        router.completion(REQUEST)
    assert [call["body"].get("model") for call in provider.calls] == [FIRST, GOOD_MODEL]
    with pytest.raises(_native.NativeError) as raised:
        router.completion(REQUEST)
    assert FAILURE.validate_json(str(raised.value))["message"].startswith(EXHAUSTED)
    assert [call["body"].get("model") for call in provider.calls] == [FIRST, GOOD_MODEL]
