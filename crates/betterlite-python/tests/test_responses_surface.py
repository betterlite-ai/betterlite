import inspect
import subprocess
import sys
from types import FunctionType, ModuleType
from typing import Final

import litellm
import pytest

import betterlite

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
    "messages.anthropic_messages",
    "messages.anthropic_messages_handler",
    "anthropic_interface.messages.create",
    "anthropic_interface.messages.acreate",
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
        parameter.replace(annotation=inspect.Parameter.empty)
        for parameter in signature.parameters.values()
    ]


@pytest.mark.parametrize("path", PUBLIC_CALLS)
def test_signatures(path: str) -> None:
    reference = parameters(litellm, path)
    assert parameters(betterlite, path) == reference


IMPORT_PROBE: Final = """
import sys
import betterlite

unexpected = {"openai", "httpx"}.intersection(sys.modules)
if unexpected:
    raise SystemExit(f"import betterlite loaded {sorted(unexpected)}")

original = betterlite.responses
from betterlite.responses.main import responses

if not callable(responses) or betterlite.responses is not responses or original is not responses:
    raise SystemExit("betterlite.responses must remain the function from betterlite.responses.main")
"""


def test_imports() -> None:
    # Use the interpreter selected by uv run so the child sees the same wheel without pytest.
    command = [sys.executable, "-c", IMPORT_PROBE]
    if sys.platform == "linux":
        command = ["setpriv", "--pdeathsig", "KILL", "--", *command]
    subprocess.run(command, check=True, timeout=30)
