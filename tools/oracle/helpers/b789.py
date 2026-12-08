from collections.abc import Callable
from importlib import import_module
from pathlib import Path
from typing import Final, Literal, Protocol, TypedDict, cast

from litellm.proxy._types import UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)

Failure = Literal["read", "write", "archive", "delete", "cache"]
Function = Literal["change_password", "revoke", "logout"]


class Caller(TypedDict):
    user_id: str | None
    team_id: str | None
    token: str | None
    metadata: JsonValue


class SessionSeed(TypedDict):
    token: str | None
    user_id: str
    team_id: str


class Step(TypedDict):
    function: Function
    database: bool
    caller: Caller
    current_password: str
    new_password: str
    stored_password: str | None
    general_settings: dict[str, JsonValue]
    breached: bool
    keep_hashed_token: str | None
    changed_by: str | None
    failures: list[Failure]


class Input(TypedDict):
    now: int
    sessions: list[SessionSeed]
    steps: list[Step]


class Scenario(Protocol):
    def prepare(self, step: Step) -> None: ...

    @property
    def effects(self) -> list[str]: ...


class World(Protocol):
    def build(self, sessions: list[SessionSeed], error: type[RuntimeError]) -> Scenario: ...


Auth = Callable[[Caller], UserAPIKeyAuth]


class Runner(Protocol):
    def run_input(self, input_value: Input, world: World, auth: Auth) -> JsonValue: ...


def caller_auth(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth.model_construct(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
        user_id=caller["user_id"],
        team_id=caller["team_id"],
        token=caller["token"],
        metadata=caller["metadata"],  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
    )


__path__ = [str(Path(__file__).with_suffix(""))]

RUNNER: Final[Runner] = cast(Runner, import_module("b789.fixtures.adapter"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/password_endpoints.py#L76-L80
WORLD: Final[World] = cast(World, import_module("b789.fixtures.world"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/session_endpoints.py#L53-L59


def run(input_value: Input) -> JsonValue:
    answer = RUNNER.run_input(input_value, WORLD, caller_auth)
    return JSON.validate_python(answer)
