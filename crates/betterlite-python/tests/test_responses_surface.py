import asyncio
import inspect
import subprocess
import sys
from types import FunctionType, ModuleType
from typing import Final

import litellm
import pytest
from test_responses_retries import AsyncFailingCall, FailingCall

import betterlite
from betterlite._endpoints.payload import CallValue
from betterlite.responses.main import aresponses_with_retries, responses_with_retries

PUBLIC_CALLS: Final = (
    "responses",
    "aresponses",
    "aresponses_api_with_mcp",
    "responses_with_retries",
    "aresponses_with_retries",
    "get_responses",
    "aget_responses",
    "delete_responses",
    "adelete_responses",
    "cancel_responses",
    "acancel_responses",
    "list_input_items",
    "alist_input_items",
    "compact_responses",
    "acompact_responses",
    "mock_responses_api_response",
    "anthropic_messages",
    "anthropic_messages_handler",
    "messages.anthropic_messages",
    "messages.anthropic_messages_handler",
    "anthropic.messages.create",
    "anthropic.messages.acreate",
    "anthropic_interface.messages.create",
    "anthropic_interface.messages.acreate",
    "agenerate_content",
    "google_genai.generate_content",
    "google_genai.agenerate_content",
    "google_genai.generate_content_stream",
    "google_genai.agenerate_content_stream",
    "interactions.create",
    "interactions.acreate",
    "interactions.get",
    "interactions.aget",
    "interactions.delete",
    "interactions.adelete",
    "interactions.cancel",
    "interactions.acancel",
)


def parameters(package: ModuleType, path: str) -> list[inspect.Parameter]:
    # Importing a missing submodule here would install it on the package and hide the gap.
    *parents, name = path.split(".")
    module = package
    for parent in parents:
        children: dict[str, ModuleType] = dict(inspect.getmembers(module, inspect.ismodule))
        assert parent in children, f"Missing module {module.__name__}.{parent}"
        module = children[parent]
    functions: dict[str, FunctionType] = dict(inspect.getmembers(module, inspect.isfunction))
    assert name in functions, f"Missing function {module.__name__}.{name}"
    signature = inspect.signature(functions[name])
    return [
        parameter.replace(annotation=None)
        for parameter in signature.parameters.values()
    ]


@pytest.mark.parametrize("path", PUBLIC_CALLS)
def test_signatures(path: str) -> None:
    reference = parameters(litellm, path)
    assert parameters(betterlite, path) == reference


@pytest.mark.parametrize(
    ("name", "value"),
    [("num_retries", "three"), ("retry_strategy", 1), ("original_function", "responses")],
)
def test_signatures_retry_options(name: str, value: str | int) -> None:
    with pytest.raises(TypeError, match=name):
        responses_with_retries(**{name: value})
    with pytest.raises(TypeError, match=name):
        asyncio.run(aresponses_with_retries(**{name: value}))


def test_signatures_retry_calls() -> None:
    limit = 2
    error = RuntimeError("retry limit reached")
    sync_call = FailingCall(limit, error)
    async_call = AsyncFailingCall(limit, error)
    with pytest.raises(RuntimeError, match="retry limit reached"):
        responses_with_retries(
            original_function=sync_call, num_retries=limit, retry_strategy="constant_retry",
            model="gpt-4o",
        )
    with pytest.raises(RuntimeError, match="retry limit reached"):
        asyncio.run(aresponses_with_retries(
            original_function=async_call, num_retries=limit, retry_strategy="constant_retry",
            model="gpt-4o",
        ))
    expected: dict[str, CallValue] = {"num_retries": 0, "max_retries": 0, "model": "gpt-4o"}
    assert sync_call.kwargs == [expected] * limit
    assert async_call.kwargs == [expected] * limit


IMPORT_PROBE: Final = """
import sys
import betterlite

unexpected = {
    "openai", "httpx", "betterlite.responses", "betterlite._responses",
    "betterlite._response_lifecycle", "betterlite.messages", "betterlite.anthropic_interface",
    "betterlite.google_genai", "betterlite.interactions",
    "betterlite._genai", "betterlite._messages",
}.intersection(sys.modules)
if unexpected:
    raise SystemExit(f"import betterlite loaded {sorted(unexpected)}")

if sys.argv[1] == "package":
    from betterlite import responses as original
else:
    from betterlite.responses.main import responses as original

from betterlite.responses.main import responses

if not callable(responses) or betterlite.responses is not responses or original is not responses:
    raise SystemExit("betterlite.responses must remain the function from betterlite.responses.main")

from betterlite import agenerate_content, anthropic, anthropic_messages, anthropic_messages_handler

if anthropic is not betterlite.anthropic_interface:
    raise SystemExit("anthropic must alias anthropic_interface")
if anthropic_messages is not betterlite.messages.anthropic_messages:
    raise SystemExit("anthropic_messages must come from messages")
if anthropic_messages_handler is not betterlite.messages.anthropic_messages_handler:
    raise SystemExit("anthropic_messages_handler must come from messages")
if agenerate_content is not betterlite.google_genai.agenerate_content:
    raise SystemExit("agenerate_content must come from google_genai")
if not callable(betterlite.interactions.create) or not callable(betterlite.aresponses):
    raise SystemExit("Interactions and Responses must expose callable entry points")

unexpected = {"openai", "httpx"}.intersection(sys.modules)
if unexpected:
    raise SystemExit(f"loading the API families imported {sorted(unexpected)}")

betterlite.responses = betterlite.aresponses
if betterlite.responses is not betterlite.aresponses:
    raise SystemExit("explicit assignment of a function must still work")
"""


@pytest.mark.parametrize("first", ["package", "submodule"])
def test_imports(first: str) -> None:
    # Use the interpreter selected by uv run so the child sees the same wheel without pytest.
    command = [sys.executable, "-c", IMPORT_PROBE, first]
    if sys.platform == "linux":
        command = ["setpriv", "--pdeathsig", "KILL", "--", *command]
    subprocess.run(command, check=True, timeout=30)
