from collections.abc import Callable
from types import ModuleType, SimpleNamespace
from typing import Final, cast

from fastapi import HTTPException
from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import ProxyException
from litellm.proxy.common_utils import callback_utils
from litellm.proxy.management.teams.access import TeamAccess
from litellm.proxy.management_endpoints import team_callback_endpoints as endpoints
from pydantic import JsonValue, TypeAdapter

from .models import Failure, Step, TeamCase

ENCRYPT = cast("Callable[[JsonValue], JsonValue]", callback_utils.encrypt_callback_vars)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/callback_utils.py#L717
TEAM: Final = TypeAdapter(LiteLLM_TeamTable)
JSON: Final = TypeAdapter(JsonValue)


# the proxy_server the endpoints import their database handle and cache handles from
class ProxyServer(ModuleType):
    master_key: str | None = None
    premium_user: bool = False
    litellm_proxy_admin_name: str | None = None
    prisma_client: object | None = None
    proxy_logging_obj: None = None
    user_api_key_cache: None = None


class Recorder:
    def __init__(self) -> None:
        self.written: list[str] = []
        self.where: list[dict[str, str]] = []
        self.include: list[dict[str, bool]] = []
        self.refreshed: int = 0
        self.refreshed_team: str = ""


def raise_if(failure: Failure | None) -> None:
    if failure == "http":
        raise HTTPException(status_code=418, detail={"error": "teapot"})
    if failure == "proxy":
        raise ProxyException(message="proxy says no", type="proxy_error", param="p", code=409)
    if failure == "runtime":
        raise RuntimeError("boom")


class FakePrisma:
    def __init__(self, team: LiteLLM_TeamTable | None, failure: Failure | None) -> None:
        self.team = team
        self.failure = failure
        self.requested: str = ""

    async def get_data(self, *, team_id: str, **_ignored: JsonValue) -> LiteLLM_TeamTable | None:
        self.requested = team_id
        raise_if(self.failure)
        return self.team


class FakeTable:
    def __init__(
        self,
        case: TeamCase | None,
        recorder: Recorder,
        failure: Failure | None,
        *,
        missing: bool,
    ) -> None:
        self.case = case
        self.recorder = recorder
        self.failure = failure
        self.missing = missing

    async def update(
        self,
        *,
        where: dict[str, str],
        data: dict[str, str],
        include: dict[str, bool],
    ) -> LiteLLM_TeamTable | None:
        self.recorder.where.append(where)
        self.recorder.include.append(include)
        self.recorder.written.append(data["metadata"])
        raise_if(self.failure)
        if self.missing:
            return None
        if self.case is None:
            raise RuntimeError("the case has no team to update")
        return team_row(self.case, JSON.validate_json(data["metadata"]))


class RepositoryFactory:
    def __init__(self, table: FakeTable) -> None:
        self.table = table

    def __call__(self, _prisma: FakePrisma) -> SimpleNamespace:
        return SimpleNamespace(table=self.table)


class RefreshRecorder:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def __call__(self, *, team_row: LiteLLM_TeamTable, **_ignored: JsonValue) -> None:
        self.recorder.refreshed += 1
        self.recorder.refreshed_team = team_row.team_id


class FakeOrgRoles:
    def __init__(self, *, is_admin: bool) -> None:
        self.is_admin = is_admin
        self.requested: tuple[str, str] = ("", "")

    async def is_org_admin(self, user_id: str, organization_id: str) -> bool:
        self.requested = (user_id, organization_id)
        return self.is_admin


class AccessFactory:
    def __init__(self, access: TeamAccess) -> None:
        self.access = access

    def __call__(self) -> TeamAccess:
        return self.access


def team_row(case: TeamCase, metadata: JsonValue) -> LiteLLM_TeamTable:
    members = [
        {"user_id": member["user_id"], "user_email": member["user_email"], "role": member["role"]}
        for member in case["members_with_roles"]
    ]
    return TEAM.validate_python(
        {
            "team_id": case["team_id"],
            "organization_id": case["organization_id"],
            "metadata": metadata,
            "members_with_roles": members,
        }
    )


def team_model(step: Step) -> LiteLLM_TeamTable | None:
    case = step["team"]
    if case is None:
        return None
    metadata = ENCRYPT(case["metadata"]) if step["stored_encrypted"] else case["metadata"]
    return team_row(case, metadata)


def install_fakes(step: Step, recorder: Recorder, table: FakeTable) -> None:
    access = TeamAccess(org_roles=FakeOrgRoles(is_admin=step["org_admin"]))
    endpoints.get_team_access = AccessFactory(access)  # type: ignore[attr-defined,assignment,misc]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L633
    endpoints.TeamRepository = RepositoryFactory(table)  # type: ignore[attr-defined,assignment,misc]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L657
    endpoints._refresh_cached_team = RefreshRecorder(recorder)  # type: ignore[attr-defined,assignment,misc]  # noqa: SLF001  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue, reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L674
