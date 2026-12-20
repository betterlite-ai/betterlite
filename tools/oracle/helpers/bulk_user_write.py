from datetime import UTC, datetime
from typing import Final, Literal, TypedDict

from fastapi import HTTPException
from litellm.proxy._types import NewUserRequestTeam
from litellm.proxy.management_helpers import bulk_user_creation
from litellm.proxy.management_helpers.bulk_user_creation import (
    _assignments_by_team,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L472-L484
    _error_message,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L185-L192
    _PendingUser,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L90-L95
    _PreparedUser,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L142-L145
    _row_teams,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L735-L745
    _TeamWrite,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L156-L163
    _user_create_payload,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L375-L408
    _UserRow,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L98-L136
)
from litellm.types.proxy.management_endpoints.internal_user_endpoints import BulkNewUserItem
from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)
USER_ROW: Final = TypeAdapter(_UserRow)
RESET_STEP: Final = "2d"
RESET_AT: Final = datetime(2026, 5, 3, tzinfo=UTC)


class TeamInput(TypedDict):
    team_id: str
    user_role: Literal["user", "admin"]
    max_budget_in_team: float | None


class UserInput(TypedDict):
    index: int
    user_id: str
    row: JsonValue
    teams: list[TeamInput]


class WriteInput(TypedDict):
    team_id: str
    added: list[str]
    failed: dict[str, str]


class FailureInput(TypedDict):
    kind: Literal["http", "other"]
    detail: JsonValue


class Input(TypedDict):
    function: Literal["payload", "assignments", "row_teams", "error_message"]
    users: list[UserInput]
    writes: list[WriteInput]
    failures: list[FailureInput]


def frozen_reset_time(budget_duration: str) -> datetime:
    if budget_duration != RESET_STEP:
        raise ValueError(f"the oracle pins the reset time for {RESET_STEP} only")
    return RESET_AT


bulk_user_creation.get_budget_reset_time = frozen_reset_time  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L33


def prepared_user(input_user: UserInput) -> _PreparedUser:
    teams = tuple(
        NewUserRequestTeam(
            team_id=team["team_id"],
            max_budget_in_team=team["max_budget_in_team"],
            user_role=team["user_role"],
        )
        for team in input_user["teams"]
    )
    return _PreparedUser(
        pending=_PendingUser(
            index=input_user["index"],
            request=BulkNewUserItem(user_id=input_user["user_id"]),
            user_id=input_user["user_id"],
            teams=teams,
        ),
        row=USER_ROW.validate_python(input_user["row"]),
    )


def payload_answer(prepared: _PreparedUser) -> JsonValue:
    payload = _user_create_payload(prepared)
    reset = payload["budget_reset_at"]
    reset_text: str | None = None
    if reset is not None:
        reset_text = reset.astimezone(UTC).isoformat().replace("+00:00", "Z")
    return {
        "user_id": payload["user_id"],
        "user_email": payload["user_email"],
        "user_alias": payload["user_alias"],
        "user_role": payload["user_role"],
        "team_id": payload["team_id"],
        "max_budget": payload["max_budget"],
        "spend": payload["spend"],
        "models": list(payload["models"]),
        "metadata": JSON.validate_json(payload["metadata"]),
        "max_parallel_requests": payload["max_parallel_requests"],
        "tpm_limit": payload["tpm_limit"],
        "rpm_limit": payload["rpm_limit"],
        "budget_duration": payload["budget_duration"],
        "budget_reset_at": reset_text,
        "allowed_cache_controls": list(payload["allowed_cache_controls"]),
        "sso_user_id": payload["sso_user_id"],
        "object_permission_id": payload["object_permission_id"],
        "teams": list(payload["teams"]),
        "model_max_budget": JSON.validate_json(payload["model_max_budget"]),
    }


def assignments_answer(users: list[UserInput]) -> JsonValue:
    grouped = _assignments_by_team([prepared_user(user) for user in users])
    teams: list[JsonValue] = []
    for team_id, members in grouped.items():
        entries: list[JsonValue] = []
        for member in members:
            entry: dict[str, JsonValue] = {}
            entry["user_id"] = member.user_id
            entry["user_email"] = member.user_email
            entry["role"] = member.role
            entry["max_budget_in_team"] = member.max_budget_in_team
            entries.append(entry)
        teams.append({"team_id": team_id, "members": entries})
    return {"teams": teams}


def row_teams_answer(input_value: Input) -> JsonValue:
    writes = {
        write["team_id"]: _TeamWrite(
            team_id=write["team_id"],
            after=(),
            added=frozenset(write["added"]),
            failed=dict(write["failed"]),
        )
        for write in input_value["writes"]
    }
    results: list[JsonValue] = []
    for user in input_value["users"]:
        landed, failures = _row_teams(prepared_user(user), writes)
        results.append({"landed": list(landed), "failures": list(failures)})
    return {"results": results}


def message_answer(input_failure: FailureInput) -> str:
    if input_failure["kind"] == "http":
        raised = HTTPException(status_code=400, detail=input_failure["detail"])
        return _error_message(raised)
    return _error_message(ValueError(input_failure["detail"]))


def run(input_value: Input) -> JsonValue:
    if input_value["function"] == "payload":
        answers = [payload_answer(prepared_user(user)) for user in input_value["users"]]
        return {"payloads": answers}
    if input_value["function"] == "assignments":
        return assignments_answer(input_value["users"])
    if input_value["function"] == "row_teams":
        return row_teams_answer(input_value)
    return {"messages": [message_answer(entry) for entry in input_value["failures"]]}
