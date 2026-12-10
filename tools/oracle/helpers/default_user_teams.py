from decimal import Decimal
from typing import TypedDict, assert_never, cast

import litellm
from litellm.proxy._types import NewUserRequestTeam
from litellm.proxy.management_endpoints.internal_user_endpoints import check_if_default_team_set
from pydantic import JsonValue, TypeAdapter


class Input(TypedDict):
    defaults: dict[str, JsonValue] | None


# the source returns the teams value itself, so its list annotation leaves out str and mapping
Returned = None | str | dict[str, JsonValue] | list[str] | list[NewUserRequestTeam]


def _budget(value: float | None) -> str | None:
    if value is None:
        return None
    return format(Decimal(str(value)).normalize(), "f")


def _record(record: NewUserRequestTeam) -> JsonValue:
    value: dict[str, JsonValue] = {
        "team_id": record.team_id,
        "max_budget_in_team": _budget(record.max_budget_in_team),
        "user_role": record.user_role,
    }
    return value


def _entry(team: str | NewUserRequestTeam) -> JsonValue:
    match team:
        case str() as team_id:
            return team_id
        case NewUserRequestTeam() as record:
            return _record(record)
    assert_never(team)


def _team_ids(teams: str | list[str] | list[NewUserRequestTeam]) -> list[JsonValue]:
    values: list[JsonValue] = [_entry(team) for team in teams]
    return values


def _projection(teams: Returned) -> JsonValue:
    match teams:
        case None:
            return None
        case str() as text:
            return _team_ids(text)
        case dict() as mapping:
            keys: list[JsonValue] = [_entry(key) for key in mapping]
            return keys
        case list() as items:
            return _team_ids(items)
    assert_never(teams)


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    parsed = TypeAdapter(Input).validate_python(input_value)
    litellm.default_internal_user_params = parsed["defaults"]
    returned = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L413-L434
        Returned, check_if_default_team_set()
    )
    return _projection(returned)
