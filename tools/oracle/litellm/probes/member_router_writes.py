import asyncio
from collections.abc import Mapping
from typing import Annotated, Final, Literal

from fastapi import HTTPException
from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.organization import LiteLLM_OrganizationTable
from litellm.models.project import LiteLLM_ProjectTable
from litellm.models.team import LiteLLM_TeamTable
from litellm.models.team_membership import LiteLLM_TeamMembership
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_helpers.auto_router_permissions import authorize_member_auto_router_write
from litellm.router import Router
from litellm.types.router import Deployment, updateDeployment
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnknownMemberType=false

API_KEY: Final = "sk-probe"
MEMBERSHIP_WHERE: Final = TypeAdapter(dict[str, dict[str, str]])
ORGANIZATION_WHERE: Final = TypeAdapter(dict[str, str])
PROJECT_WHERE: Final = TypeAdapter(dict[str, str])

FailureKind = Literal["none", "membership", "organization", "project", "pending"]


class CallerInput(Strict):
    user_id: str | None = None
    user_role: Literal["internal_user", "team", "org_admin"] | None = None
    team_id: str | None = None
    project_id: str | None = None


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


class CreateWrite(Strict):
    kind: Literal["create"] = "create"
    deployment: dict[str, JsonValue]


class UpdateWrite(Strict):
    kind: Literal["update"] = "update"
    patch: dict[str, JsonValue]
    existing: dict[str, JsonValue]


WriteInput = Annotated[CreateWrite | UpdateWrite, Field(discriminator="kind")]


class GrantView(Strict):
    team_id: str
    model_id: str | None
    public_name: str
    default_model: str | None
    actor_user_id: str | None
    tiers: dict[str, list[str]]
    classifier_type: str
    semantic_keyword_matching: bool


class ErrorView(Strict):
    status: int
    message: str
    error_type: str | None
    param: str | None
    code: str | None


class OkOutput(Strict):
    outcome: Literal["ok"] = "ok"
    grant: GrantView


class FailedOutput(Strict):
    outcome: Literal["failed"] = "failed"
    error: ErrorView


class MembershipTable:
    def __init__(self, row: LiteLLM_TeamMembership | None) -> None:
        self.row: LiteLLM_TeamMembership | None = row

    async def find_unique(
        self, where: Mapping[str, object], include: Mapping[str, object] | None = None
    ) -> LiteLLM_TeamMembership | None:
        _ = include
        keyed = MEMBERSHIP_WHERE.validate_python(where)
        row = self.row
        if row is None:
            return None
        key = keyed["user_id_team_id"]
        return row if row.user_id == key["user_id"] and row.team_id == key["team_id"] else None


class OrganizationTable:
    def __init__(self, row: LiteLLM_OrganizationTable | None) -> None:
        self.row: LiteLLM_OrganizationTable | None = row

    async def find_unique(
        self, where: Mapping[str, object], include: Mapping[str, object] | None = None
    ) -> LiteLLM_OrganizationTable | None:
        _ = include
        keyed = ORGANIZATION_WHERE.validate_python(where)
        row = self.row
        if row is None:
            return None
        return row if row.organization_id == keyed["organization_id"] else None


class ProjectTable:
    def __init__(self, row: LiteLLM_ProjectTable | None) -> None:
        self.row: LiteLLM_ProjectTable | None = row

    async def find_unique(
        self, where: Mapping[str, object], include: Mapping[str, object] | None = None
    ) -> LiteLLM_ProjectTable | None:
        _ = include
        keyed = PROJECT_WHERE.validate_python(where)
        row = self.row
        if row is None:
            return None
        return row if row.project_id == keyed["project_id"] else None


class FakeDb:
    def __init__(
        self,
        membership: LiteLLM_TeamMembership | None,
        organization: LiteLLM_OrganizationTable | None,
        project: LiteLLM_ProjectTable | None,
    ) -> None:
        self.litellm_teammembership: MembershipTable = MembershipTable(membership)
        self.litellm_organizationtable: OrganizationTable = OrganizationTable(organization)
        self.litellm_projecttable: ProjectTable = ProjectTable(project)


class FakePrisma:
    def __init__(self, db: FakeDb) -> None:
        self.db: FakeDb = db


def actor(caller: CallerInput) -> UserAPIKeyAuth:
    role = LitellmUserRoles(caller.user_role) if caller.user_role is not None else None
    return UserAPIKeyAuth(
        user_id=caller.user_id,
        user_role=role,
        team_id=caller.team_id,
        project_id=caller.project_id,
    )


def team_model(team: TeamInput) -> LiteLLM_TeamTable:
    return LiteLLM_TeamTable.model_validate(
        {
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
    )


def membership_model(membership: MembershipInput | None) -> LiteLLM_TeamMembership | None:
    if membership is None:
        return None
    budget = LiteLLM_BudgetTable(allowed_models=membership.allowed) if membership.allowed is not None else None
    return LiteLLM_TeamMembership(
        user_id=membership.user_id,
        team_id=membership.team_id,
        litellm_budget_table=budget,
    )


def organization_model(organization: OrganizationInput | None) -> LiteLLM_OrganizationTable | None:
    if organization is None:
        return None
    return LiteLLM_OrganizationTable(
        organization_id=organization.organization_id,
        budget_id="budget-1",
        created_by="fixture",
        updated_by="fixture",
        models=organization.models,
    )


def project_model(project: ProjectInput | None) -> LiteLLM_ProjectTable | None:
    if project is None:
        return None
    return LiteLLM_ProjectTable(
        project_id=project.project_id,
        team_id=project.team_id,
        blocked=project.blocked,
        models=project.models,
    )


def router_model(catalog: list[ModelInput]) -> Router:
    router = Router(model_list=[])
    router.set_model_list(
        [
            {"model_name": entry.model_name, "litellm_params": {"model": entry.model, "api_key": API_KEY}}
            for entry in catalog
        ]
    )
    return router


def write_models(write: WriteInput) -> tuple[Deployment | updateDeployment, Deployment | None]:
    if isinstance(write, CreateWrite):
        return Deployment.model_validate(write.deployment), None
    return updateDeployment.model_validate(write.patch), Deployment.model_validate(write.existing)


def tier_models(value: str | list[str]) -> list[str]:
    return [value] if isinstance(value, str) else list(value)


class MemberRouterWrites(Operation):
    caller: CallerInput
    team: TeamInput = Field(default_factory=TeamInput)
    membership: MembershipInput | None = None
    organization: OrganizationInput | None = None
    project: ProjectInput | None = None
    catalog: list[ModelInput] = Field(default_factory=list)
    failure: FailureKind = "none"
    objects: bool = True
    write: WriteInput

    @override
    def run(self) -> Strict:
        if self.failure != "none":
            raise ProbeError("invalid_request", "the oracle supports no injected database failure")
        if not self.objects:
            raise ProbeError("invalid_request", "the oracle supports no scenario without object rows")
        return asyncio.run(self.authorize())

    async def authorize(self) -> OkOutput | FailedOutput:
        incoming, existing = write_models(self.write)
        prisma = FakePrisma(
            FakeDb(
                membership_model(self.membership),
                organization_model(self.organization),
                project_model(self.project),
            )
        )
        try:
            grant = await authorize_member_auto_router_write(
                incoming=incoming,
                existing=existing,
                user_api_key_dict=actor(self.caller),
                team=team_model(self.team),
                premium_user=True,
                prisma_client=prisma,
                llm_router=router_model(self.catalog),
            )
        except HTTPException as error:
            return FailedOutput(
                error=ErrorView(status=error.status_code, message=str(error), error_type=None, param=None, code=None)
            )
        tiers = {tier: tier_models(value) for tier, value in grant.config.tiers.items()}
        return OkOutput(
            grant=GrantView(
                team_id=grant.team_id,
                model_id=grant.model_id,
                public_name=grant.public_name,
                default_model=grant.default_model,
                actor_user_id=grant.actor.user_id,
                tiers=tiers,
                classifier_type=grant.config.classifier_type,
                semantic_keyword_matching=grant.config.semantic_keyword_matching,
            )
        )
