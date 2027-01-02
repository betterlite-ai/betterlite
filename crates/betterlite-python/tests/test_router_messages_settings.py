import asyncio
import importlib
from typing import Final, Literal, Protocol

import pytest
from messages_server import (
    API_KEY_HEADER,
    BAD_KEY,
    GOOD_KEY,
    LITELLM_ERRORS,
    MESSAGES,
    MESSAGES_PATH,
    MODEL,
    REQUEST,
    SYSTEM_BLOCKS,
    THINKING,
    MessagesServer,
    Request,
    recorded_header,
)
from pydantic import JsonValue
from test_anthropic_messages import (
    BETTERLITE,
    LITELLM,
    MAX_TOKENS,
    REASONING_AUTO_SUMMARY,
    assert_default_marks,
    cache_globals,
)
from test_native_router_call import deployment

from betterlite import Router
from betterlite._messages.calls import router_settings
from betterlite.exceptions import UnsupportedParamsError

GROUP: Final = "claude-group"
DEFAULT_TOKENS: Final = 17


class ReferenceRouter(Protocol):
    async def anthropic_messages(
        self, *, model: str, messages: list[dict[str, JsonValue]], **kwargs: JsonValue
    ) -> Request: ...


class RouterFactory(Protocol):
    def __call__(
        self, *, model_list: list[dict[str, JsonValue]], num_retries: int
    ) -> ReferenceRouter: ...


class Reference(Protocol):
    def __getattr__(self, name: str) -> RouterFactory: ...


def routers(server: MessagesServer, model: str = MODEL) -> tuple[Router, ReferenceRouter]:
    reference: Reference = importlib.import_module("litellm")
    models = [deployment(GROUP, f"anthropic/{model}", server.url, GOOD_KEY)]
    ours = Router(model_list=models, num_retries=0)
    return ours, reference.Router(model_list=models, num_retries=0)


def set_modules(monkeypatch: pytest.MonkeyPatch, name: str, *, value: JsonValue) -> None:
    for module in (BETTERLITE, LITELLM):
        # ast-grep-ignore: no-string-mocking
        monkeypatch.setattr(module, name, value)


async def posted(
    router: Router | ReferenceRouter, server: MessagesServer, **options: JsonValue
) -> Request:
    prompt: list[dict[str, JsonValue]] = [{"role": "user", "content": "Hi"}]
    index = len(server.calls)
    await router.anthropic_messages(
        model=GROUP, messages=prompt, max_tokens=MAX_TOKENS, **options
    )
    (call,) = server.calls[index:]
    assert call["path"] == MESSAGES_PATH
    assert recorded_header(server, index, API_KEY_HEADER) == GOOD_KEY
    return call["body"]


def test_router_cache_global(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        pair = routers(server)
        cache_globals(monkeypatch, enabled=False)
        for router in pair:
            body = runner.run(posted(router, server, system=SYSTEM_BLOCKS))
            assert body["system"] == SYSTEM_BLOCKS
            assert body["messages"] == MESSAGES
            assert "cache_control" not in body
        cache_globals(monkeypatch, enabled=True)
        for router in pair:
            body = runner.run(posted(router, server, system=SYSTEM_BLOCKS))
            assert_default_marks(body, {"type": "ephemeral"})


def test_router_cache_ttl(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        pair = routers(server)
        cache_globals(monkeypatch, enabled=True, ttl="1h")
        for router in pair:
            body = runner.run(posted(router, server, system=SYSTEM_BLOCKS))
            assert_default_marks(body, {"type": "ephemeral", "ttl": "1h"})


def test_router_drop_params(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        ours, reference = routers(server, "claude-opus-4-7")
        set_modules(monkeypatch, "drop_params", value=False)
        with pytest.raises(UnsupportedParamsError) as rejected:
            runner.run(posted(ours, server, temperature=0.5))
        with pytest.raises(LITELLM_ERRORS.UnsupportedParamsError) as expected:
            runner.run(posted(reference, server, temperature=0.5))
        error_name = type(rejected.value).__name__
        assert error_name == type(expected.value).__name__ == "UnsupportedParamsError"
        assert server.calls == []
        set_modules(monkeypatch, "drop_params", value=True)
        for router in (ours, reference):
            body = runner.run(posted(router, server, temperature=0.5))
            assert "temperature" not in body


@pytest.mark.parametrize("source", ["module", "environment"])
def test_router_auto_summary(
    monkeypatch: pytest.MonkeyPatch, source: Literal["module", "environment"]
) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        pair = routers(server)
        set_modules(monkeypatch, "reasoning_auto_summary", value=source == "module")
        if source == "environment":
            monkeypatch.setenv(REASONING_AUTO_SUMMARY, "true")
        else:
            monkeypatch.delenv(REASONING_AUTO_SUMMARY, raising=False)
        for router in pair:
            body = runner.run(posted(router, server, thinking=THINKING))
            assert body["thinking"] == {**THINKING, "display": "summarized"}


def test_router_settings_error(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        ours, reference = routers(server)
        set_modules(monkeypatch, "reasoning_auto_summary", value=False)
        monkeypatch.setenv(REASONING_AUTO_SUMMARY, "")
        for router in (ours, reference):
            body = runner.run(posted(router, server, thinking=THINKING))
            assert body["thinking"] == THINKING
        server.calls.clear()
        monkeypatch.setenv(REASONING_AUTO_SUMMARY, "invalid")
        with pytest.raises(Exception, match="router_settings") as raised:
            runner.run(posted(ours, server, thinking=THINKING))
        assert type(raised.value).__name__ == "Exception"
        assert server.calls == []


def test_router_settings_wire(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        pair = routers(server)
        set_modules(monkeypatch, "api_key", value=BAD_KEY)
        set_modules(monkeypatch, "api_base", value=f"{server.url}/ignored")
        set_modules(monkeypatch, "max_tokens", value=DEFAULT_TOKENS)
        set_modules(monkeypatch, "use_chat_completions_url_for_anthropic_messages", value=True)
        wire = REQUEST.validate_json(router_settings())
        assert wire.keys() == {"settings", "prompt_caching"}
        settings = REQUEST.validate_python(wire["settings"])
        assert settings["default_max_tokens"] == DEFAULT_TOKENS
        assert settings["use_chat_completions_url_for_anthropic_messages"] is True
        for router in pair:
            body = runner.run(posted(router, server))
            assert body["max_tokens"] == MAX_TOKENS
