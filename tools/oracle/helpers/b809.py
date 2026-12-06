import asyncio
import contextlib
import io
from importlib import import_module
from pathlib import Path
from typing import Final, Protocol, cast

from litellm.proxy.management_endpoints import team_endpoints
from pydantic import JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

__path__ = [str(Path(__file__).with_suffix(""))]

from b809.fixtures.types import BudgetResetFunction, SpendResetFunction


class Tables(Protocol):
    async def spend_answer(
        self,
        call: dict[str, JsonValue],
        reset: SpendResetFunction,
    ) -> dict[str, JsonValue]: ...

    async def budget_answer(
        self,
        call: dict[str, JsonValue],
        reset: BudgetResetFunction,
    ) -> dict[str, JsonValue]: ...


TABLES: Final[Tables] = cast(Tables, import_module("b809.fixtures.answers"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3880-L4130


async def answer(call: dict[str, JsonValue]) -> dict[str, JsonValue]:
    if call["endpoint"] == "spend":
        reset = cast(SpendResetFunction, team_endpoints.reset_team_member_spend_fn)  # noqa: E501  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3970-L4033
        return await TABLES.spend_answer(call, reset)
    budget_reset = cast(BudgetResetFunction, team_endpoints.reset_team_member_budget_fn)  # noqa: E501  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L4069-L4123
    return await TABLES.budget_answer(call, budget_reset)


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        answer_value = asyncio.run(answer(input_value))
    return JSON.validate_python(answer_value)
