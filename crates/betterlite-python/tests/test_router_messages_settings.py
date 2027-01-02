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


def routers(server: MessagesServer | None, model: str = MODEL) -> tuple[Router, ReferenceRouter]:
    reference: Reference = importlib.import_module("litellm")
    provider = f"anthropic/{model}"
    models: list[dict[str, JsonValue]]
    if server is None:
        models = [{"model_name": GROUP, "litellm_params": {"model": provider}}]
    else:
        models = [deployment(GROUP, provider, server.url, GOOD_KEY)]
    ours = Router(model_list=models, num_retries=0)
    return ours, reference.Router(model_list=models, num_retries=0)


def set_modules(monkeypatch: pytest.MonkeyPatch, name: str, *, value: JsonValue) -> None:
    for module in (BETTERLITE, LITELLM):
        # ast-grep-ignore: no-string-mocking
        monkeypatch.setattr(module, name, value)


async def posted(
    router: Router | ReferenceRouter,
    server: MessagesServer,
    *,
    key: str = GOOD_KEY,
    path: str = MESSAGES_PATH,
    **options: JsonValue,
) -> Request:
    prompt: list[dict[str, JsonValue]] = [{"role": "user", "content": "Hi"}]
    index = len(server.calls)
    await router.anthropic_messages(
        model=GROUP, messages=prompt, max_tokens=MAX_TOKENS, **options
    )
    (call,) = server.calls[index:]
    assert call["path"] == path
    assert recorded_header(server, index, API_KEY_HEADER) == key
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


@pytest.mark.parametrize(("enabled", "disabled"), [("true", "false"), ("t", "f"), ("y", "n")])
def test_router_drop_string(
    monkeypatch: pytest.MonkeyPatch, enabled: str, disabled: str
) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        ours, reference = routers(server, "claude-opus-4-7")
        set_modules(monkeypatch, "drop_params", value=False)
        with pytest.raises(UnsupportedParamsError):
            runner.run(posted(ours, server, temperature=0.5, drop_params=disabled))
        with pytest.raises(LITELLM_ERRORS.UnsupportedParamsError):
            runner.run(posted(reference, server, temperature=0.5, drop_params=disabled))
        assert server.calls == []
        for router in (ours, reference):
            body = runner.run(posted(router, server, temperature=0.5, drop_params=enabled))
            assert "temperature" not in body
            assert "drop_params" not in body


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


@pytest.mark.parametrize("mock_response", [None, "local answer"])
def test_router_settings_error(monkeypatch: pytest.MonkeyPatch, mock_response: str | None) -> None:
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
            runner.run(posted(ours, server, thinking=THINKING, mock_response=mock_response))
        assert type(raised.value).__name__ == "Exception"
        assert REASONING_AUTO_SUMMARY in str(raised.value)
        assert server.calls == []


def test_router_live_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        monkeypatch.setenv("ANTHROPIC_API_KEY", GOOD_KEY)
        monkeypatch.setenv("ANTHROPIC_API_BASE", server.url)
        pair = routers(None)
        set_modules(monkeypatch, "api_key", value=BAD_KEY)
        set_modules(monkeypatch, "api_base", value=f"{server.url}/ignored")
        for router in pair:
            runner.run(posted(router, server))
        rotated = "rotated-key"
        monkeypatch.setenv("ANTHROPIC_API_KEY", rotated)
        monkeypatch.setenv("ANTHROPIC_API_BASE", f"{server.url}/rotated")
        assert rotated not in router_settings()
        for router in pair:
            body = runner.run(
                posted(router, server, key=rotated, path=f"/rotated{MESSAGES_PATH}")
            )
            assert "api_key" not in body
            assert "api_base" not in body


def test_router_settings_wire(monkeypatch: pytest.MonkeyPatch) -> None:
    with MessagesServer() as server, asyncio.Runner() as runner:
        pair = routers(server)
        monkeypatch.setenv("ANTHROPIC_API_KEY", BAD_KEY)
        monkeypatch.setenv("ANTHROPIC_API_BASE", f"{server.url}/ignored")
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
