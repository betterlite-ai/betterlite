import asyncio
from collections.abc import Iterator
from contextlib import closing
from typing import Final

import pytest
from completion_server import CHAT_PATH, GOOD_MODEL, completion_payload
from endpoint_server import GOOD_KEY, RESPONSES, EndpointServer
from pydantic import JsonValue
from test_native_router_cooldown import deployment
from test_router_calls import PROMPT

import betterlite
from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT, CallValue

BARE_MODEL: Final = "gpt-4o-mini"
DEFAULT_TOOLS: Final[list[JsonValue]] = [{"type": "function", "function": {"name": "default"}}]
DEPLOYMENT_TOOLS: Final[list[JsonValue]] = [{"type": "function", "function": {"name": "region"}}]
REQUEST_TOOLS: Final[list[JsonValue]] = [{"type": "function", "function": {"name": "lookup"}}]
OVERRIDES: Final[dict[str, CallValue]] = {"tools": REQUEST_TOOLS, "tool_choice": "none"}


@pytest.fixture
def tool_server(monkeypatch: pytest.MonkeyPatch) -> Iterator[EndpointServer]:
    monkeypatch.setitem(RESPONSES, CHAT_PATH, completion_payload(GOOD_MODEL))
    costs = betterlite.model_cost.copy()
    models = betterlite.open_ai_chat_completion_models.copy()
    suppress_debug = betterlite.suppress_debug_info
    try:
        with closing(EndpointServer()) as server:
            yield server
    finally:
        betterlite.model_cost.clear()
        betterlite.model_cost.update(costs)
        betterlite.open_ai_chat_completion_models.intersection_update(models)
        betterlite.suppress_debug_info = suppress_debug


@pytest.mark.parametrize("asynchronous", [False, True], ids=["sync", "async"])
@pytest.mark.parametrize(
    ("selected", "overrides", "expected"),
    [
        pytest.param(GOOD_MODEL, {}, (DEPLOYMENT_TOOLS, "required"), id="deployment-wins"),
        pytest.param(BARE_MODEL, {}, (DEFAULT_TOOLS, "auto"), id="defaults-fill-absent"),
        pytest.param(
            GOOD_MODEL, OVERRIDES, (DEPLOYMENT_TOOLS + REQUEST_TOOLS, "none"),
            id="deployment-then-request",
        ),
        pytest.param(BARE_MODEL, OVERRIDES, (REQUEST_TOOLS, "none"), id="request-wins"),
        pytest.param(
            GOOD_MODEL, {"tools": REQUEST_TOOLS}, (DEPLOYMENT_TOOLS + REQUEST_TOOLS, "required"),
            id="deployment-choice-with-request-tools",
        ),
        pytest.param(
            BARE_MODEL, {"tool_choice": "none"}, (DEFAULT_TOOLS, "none"),
            id="default-tools-with-request-choice",
        ),
    ],
)
def test_build_tool_defaults(
    tool_server: EndpointServer, selected: str, overrides: dict[str, CallValue],
    expected: tuple[list[JsonValue], str], *, asynchronous: bool,
) -> None:
    base = f"{tool_server.url}/v1"
    equipped = deployment(base, GOOD_MODEL, GOOD_KEY, 1 if selected == GOOD_MODEL else 2)
    bare = deployment(base, BARE_MODEL, GOOD_KEY, 1 if selected == BARE_MODEL else 2)
    params = JSON_OBJECT.validate_python(equipped["litellm_params"])
    equipped["litellm_params"] = {**params, "tools": DEPLOYMENT_TOOLS, "tool_choice": "required"}
    router = Router(
        [equipped, bare], num_retries=0,
        default_litellm_params={"tools": DEFAULT_TOOLS, "tool_choice": "auto"},
    )
    if asynchronous:
        _ = asyncio.run(router.acompletion("group", PROMPT, **overrides))
    else:
        _ = router.completion("group", PROMPT, **overrides)
    (sent,) = tool_server.calls
    body = JSON_OBJECT.validate_json(sent["body"])
    assert sent["path"] == CHAT_PATH
    assert body["model"] == selected
    assert (body["tools"], body["tool_choice"]) == expected
