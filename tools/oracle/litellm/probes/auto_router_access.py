import asyncio
import sys
from collections.abc import Generator
from contextlib import contextmanager
from types import ModuleType
from typing import Final, Literal

from fastapi import HTTPException
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.models.team import LiteLLM_TeamTableCachedObj
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.auth import auth_checks as auth_checks_module
from litellm.proxy.auth.auto_router_checks import authorize_member_auto_router_inference
from litellm.proxy.management_helpers import auto_router_permissions as permissions_module
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.router import Router
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnknownMemberType=false

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ACTOR: Final = TypeAdapter(UserAPIKeyAuth)
# the source imports both modules inside the call, so load them here, before the oracle records warnings
WARMED: Final = (auth_checks_module, permissions_module)

FailureKind = Literal[
    "none",
    "team_not_found",
    "team_unavailable",
    "membership",
    "organization",
    "project",
    "pending",
]


def manage_permissions() -> list[str]:
    return ["/auto_router/manage"]


class TeamInput(Strict):
    team_id: str = "team-1"
    models: list[str] = Field(default_factory=list)
    members: list[str] = Field(default_factory=list)
    permissions: list[str] | None = Field(default_factory=manage_permissions)
    blocked: bool = False
    organization_id: str | None = None
    aliases: dict[str, str] = Field(default_factory=dict)


class MembershipInput(Strict):
    user_id: str
    team_id: str
    allowed: list[str] | None = None


class OrganizationInput(Strict):
    organization_id: str
    models: list[str] = Field(default_factory=list)


class ProjectInput(Strict):
    project_id: str
    team_id: str | None = None
    blocked: bool = False
    models: list[str] = Field(default_factory=list)


class ModelInput(Strict):
    model_name: str
    model: str


class ErrorView(Strict):
    status: int
    message: str
    error_type: str | None
    param: str | None
    code: str | None


class OkOutput(Strict):
    outcome: Literal["ok"] = "ok"


class FailedOutput(Strict):
    outcome: Literal["failed"] = "failed"
    error: ErrorView


# a non-None prisma_client; the seeded team cache answers before any of its tables are read
class FakePrisma:
    pass


class ProxyServer(ModuleType):
    prisma_client: object | None
    user_api_key_cache: UserApiKeyCache
    proxy_logging_obj: None

    def __init__(self, name: str, prisma: object | None, cache: UserApiKeyCache) -> None:
        super().__init__(name)
        self.prisma_client = prisma
        self.user_api_key_cache = cache
        self.proxy_logging_obj = None


@contextmanager
def fake_proxy(prisma: object | None, cache: UserApiKeyCache) -> Generator[None]:
    module = ProxyServer(PROXY_MODULE, prisma, cache)
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    try:
        yield
    finally:
        if saved is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved


def cached_team(team: TeamInput) -> LiteLLM_TeamTableCachedObj:
    fields: dict[str, object] = {
        "team_id": team.team_id,
        "blocked": team.blocked,
        "models": team.models,
        "members_with_roles": [{"user_id": member, "role": "user"} for member in team.members],
        "team_member_permissions": team.permissions,
        "organization_id": team.organization_id,
        "litellm_model_table": {
            "model_aliases": team.aliases,
            "created_by": "fixture",
            "updated_by": "fixture",
        },
    }
    return LiteLLM_TeamTableCachedObj.model_validate(fields)


def copy_fields(fields: dict[str, JsonValue]) -> dict[str, object]:
    copied: dict[str, object] = {}
    for key, value in fields.items():
        copied[key] = value
    return copied


def typed_kwargs(raw: dict[str, JsonValue]) -> dict[str, object]:
    channel = "litellm_metadata" if "litellm_metadata" in raw else "metadata"
    kwargs = copy_fields(raw)
    metadata = raw.get(channel)
    if not isinstance(metadata, dict):
        return kwargs
    actor = metadata.get("user_api_key_auth")
    if not isinstance(actor, dict):
        return kwargs
    typed = copy_fields(metadata)
    typed["user_api_key_auth"] = ACTOR.validate_python(actor)
    kwargs[channel] = typed
    return kwargs


class AutoRouterAccess(Operation):
    request_kwargs: dict[str, JsonValue]
    deployment: dict[str, JsonValue] | None = None
    team: TeamInput = Field(default_factory=TeamInput)
    membership: MembershipInput | None = None
    organization: OrganizationInput | None = None
    project: ProjectInput | None = None
    catalog: list[ModelInput] = Field(default_factory=list)
    failure: FailureKind = "none"
    database: bool = True

    @override
    def run(self) -> Strict:
        if self.failure != "none":
            raise ProbeError("invalid_request", "the oracle supports no injected database failure")
        if self.membership is not None or self.organization is not None or self.project is not None:
            raise ProbeError("invalid_request", "the oracle supports no dependency rows")
        return asyncio.run(self.authorize())

    async def authorize(self) -> OkOutput | FailedOutput:
        cache = UserApiKeyCache(in_memory_cache=InMemoryCache())
        if self.database:
            team = cached_team(self.team)
            await cache.async_set_cache(
                key=f"team_id:{team.team_id}",
                value=team,
                model_type=LiteLLM_TeamTableCachedObj,
            )
        prisma: object | None = None if not self.database else FakePrisma()
        with fake_proxy(prisma, cache):
            try:
                await authorize_member_auto_router_inference(
                    deployment=self.deployment,
                    request_kwargs=typed_kwargs(self.request_kwargs),
                    llm_router=Router(model_list=[]),
                )
            except HTTPException as error:
                return FailedOutput(
                    error=ErrorView(
                        status=error.status_code,
                        message=str(error),
                        error_type=None,
                        param=None,
                        code=None,
                    )
                )
        return OkOutput()
