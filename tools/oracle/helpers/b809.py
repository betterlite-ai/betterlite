import asyncio
import contextlib
import io
from importlib import import_module
from pathlib import Path
from typing import Final, Protocol, cast

from pydantic import JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Tables(Protocol):
    async def spend_answer(self, call: dict[str, JsonValue]) -> dict[str, JsonValue]: ...

    async def budget_answer(self, call: dict[str, JsonValue]) -> dict[str, JsonValue]: ...


__path__ = [str(Path(__file__).with_suffix(""))]
TABLES: Final[Tables] = cast(Tables, import_module("b809.fixtures.answers"))  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3880-L4130


async def answer(call: dict[str, JsonValue]) -> dict[str, JsonValue]:
    if call["endpoint"] == "spend":
        return await TABLES.spend_answer(call)
    return await TABLES.budget_answer(call)


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        answer_value = asyncio.run(answer(input_value))
    return JSON.validate_python(answer_value)
