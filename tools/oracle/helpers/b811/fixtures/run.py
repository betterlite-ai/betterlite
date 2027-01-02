import asyncio
from collections.abc import Mapping
from datetime import datetime
from http import HTTPStatus
from typing import Final, TypedDict

from fastapi import APIRouter, FastAPI
from httpx import ASGITransport, AsyncClient, Response
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from pydantic import JsonValue, TypeAdapter, ValidationError

from .patches import CallerAnswer, caller_auth, install
from .types import DELETE_RESULT, JSON, Outcome, Spec
from .world import World

INSTANTS: Final = frozenset({"created_at", "updated_at", "deleted_at", "budget_reset_at"})
ENCODED: Final = frozenset(
    {
        "members_with_roles",
        "metadata",
        "model_spend",
        "model_max_budget",
        "router_settings",
        "before_value",
    }
)
TIMESTAMP: Final = "<timestamp>"
DRAIN_TURNS: Final = 50


class ErrorDetail(TypedDict):
    error: str


class ErrorBody(TypedDict):
    detail: JsonValue


BODY: Final[TypeAdapter[ErrorBody]] = TypeAdapter(ErrorBody)
ERROR_DETAIL: Final[TypeAdapter[ErrorDetail]] = TypeAdapter(ErrorDetail)


def normalize_value(value: JsonValue) -> JsonValue:
    match value:
        case dict(items):
            return normalize_mapping(items)
        case list(entries):
            return [normalize_value(entry) for entry in entries]
        case str():
            return value
        case None | bool() | int() | float():
            return value


def normalize_mapping(record: Mapping[str, JsonValue | datetime]) -> dict[str, JsonValue]:
    normalized: dict[str, JsonValue] = {}
    for name, value in record.items():
        if name in INSTANTS and value is not None:
            normalized[name] = TIMESTAMP
        else:
            match value:
                case datetime():
                    normalized[name] = TIMESTAMP
                case str(text) if name in ENCODED:
                    normalized[name] = normalize_text(text)
                case str():
                    normalized[name] = value
                case list() | dict() | None | bool() | int() | float():
                    normalized[name] = normalize_value(value)
    return normalized


def normalize_text(text: str) -> JsonValue:
    try:
        parsed = JSON.validate_json(text)
    except ValidationError:
        return text
    return normalize_value(parsed)


def error_text(response: Response) -> str:
    if response.status_code == HTTPStatus.OK:
        return ""
    body = BODY.validate_json(response.text)
    match body["detail"]:
        case str(text):
            return text
        case dict():
            return ERROR_DETAIL.validate_python(body["detail"])["error"]
        case list() | None | bool() | int() | float():
            return response.text


async def answer(router: APIRouter, spec: Spec) -> Outcome:
    if spec["fail_at"] is not None:
        raise RuntimeError(f"the helper does not inject {spec['fail_at']}")
    world = World(spec)
    install(world)
    app = FastAPI()
    app.include_router(router)
    # callers here are not sent through auth; the route only asks who is making the delete
    app.dependency_overrides[user_api_key_auth] = CallerAnswer(caller_auth(spec["caller"]))  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432
    headers: dict[str, str] = {}
    if spec["litellm_changed_by"] is not None:
        headers["litellm-changed-by"] = spec["litellm_changed_by"]
    transport = ASGITransport(app=app)
    async with AsyncClient(transport=transport, base_url="http://oracle") as client:
        body = {"team_ids": spec["team_ids"]}
        response = await client.post("/team/delete", json=body, headers=headers)
    for _ in range(DRAIN_TURNS):
        await asyncio.sleep(0)
    return outcome(response, world)


def outcome(response: Response, world: World) -> Outcome:
    deleted_teams = (
        DELETE_RESULT.validate_json(response.text)["deleted_teams"]
        if response.status_code == HTTPStatus.OK
        else []
    )
    return {
        "status": response.status_code,
        "error": error_text(response),
        "deleted_teams": deleted_teams,
        "events": world.events,
        "archives": [normalize_mapping(record) for record in world.archives],
        "audits": [
            normalize_mapping(row.record) for row in sorted(world.audits)
        ],
        "key_archives": world.key_archives,
        "key_audits": world.key_audits,
        "users": [
            {"user_id": user.user_id, "teams": user.teams} for user in world.users
        ],
        "memberships": [
            {"user_id": user_id, "team_id": team_id}
            for user_id, team_id in world.memberships
        ],
        "teams": sorted(world.teams),
        "deleted": sorted(world.deleted),
        "metrics": [],
    }
