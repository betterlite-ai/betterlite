from importlib import import_module
from pathlib import Path
from typing import Final, Protocol, TypedDict, cast

import litellm
from pydantic import JsonValue


class StoredUser(TypedDict):
    user_id: str
    user_email: str | None


class Input(TypedDict):
    users: list[dict[str, JsonValue]]
    caller_role: str | None
    defaults: dict[str, JsonValue] | None
    stored: list[StoredUser]
    teams: list[dict[str, JsonValue]]
    failures: dict[str, list[str]]
    prepare_extra: dict[str, JsonValue]
    billable: int
    key_response: JsonValue


class Fixtures(Protocol):
    def run(self, fields: Input) -> JsonValue: ...


__path__ = [str(Path(__file__).with_suffix(""))]
FIXTURES: Final = cast(Fixtures, import_module("user_bulk_create.fixtures"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L763


def run(input_value: Input) -> JsonValue:
    # Fixtures normalize tuple-valued key arguments and read LiteLLM's minimal HTTP scope.
    litellm.default_internal_user_params = input_value["defaults"]
    return FIXTURES.run(input_value)
