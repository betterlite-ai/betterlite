from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from typing import Literal, NotRequired, Protocol, TypedDict

from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue
from typing_extensions import override


@dataclass
class DeploymentRow:
    model_id: str
    model_name: str
    model_info: dict[str, JsonValue]


@dataclass
class BudgetRow:
    budget_id: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: str | None


@dataclass
class LinkRow:
    access_group_name: str
    spend: float
    budget_id: str | None
    created_by: str | None
    updated_by: str | None
    litellm_budget_table: BudgetRow | None


class BudgetCreateEffect(TypedDict):
    kind: Literal["budget_create"]
    budget_id: str
    created_by: str
    updated_by: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None


class BudgetUpdateEffect(TypedDict):
    kind: Literal["budget_update"]
    budget_id: str
    updated_by: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: str | None


class LinkUpsertEffect(TypedDict):
    kind: Literal["link_upsert"]
    access_group_name: str
    create_budget_id: str | None
    create_created_by: str
    create_updated_by: str
    update_budget_id: str | None
    update_updated_by: str


class LinkDeleteEffect(TypedDict):
    kind: Literal["link_delete"]
    access_group_name: str


Effect = BudgetCreateEffect | BudgetUpdateEffect | LinkUpsertEffect | LinkDeleteEffect


class BudgetState(TypedDict):
    budget_id: str
    max_budget: float | None
    soft_budget: float | None
    budget_duration: str | None
    budget_reset_at: NotRequired[str]


class LinkState(TypedDict):
    access_group_name: str
    spend: float
    budget_id: str | None
    created_by: str | None
    updated_by: str | None


class State(TypedDict):
    budgets: list[BudgetState]
    links: list[LinkState]


class Answer(TypedDict):
    status: int
    body: JsonValue
    effects: list[Effect]
    state: State


class BudgetCreateData(TypedDict):
    max_budget: NotRequired[float]
    soft_budget: NotRequired[float]
    budget_duration: NotRequired[str]
    created_by: str
    updated_by: str


class BudgetUpdateData(TypedDict):
    budget_id: str
    updated_by: str
    max_budget: NotRequired[float]
    soft_budget: NotRequired[float]
    budget_duration: NotRequired[str]
    budget_reset_at: NotRequired[datetime]


class LinkCreateData(TypedDict):
    access_group_name: str
    budget_id: str | None
    created_by: str
    updated_by: str


class LinkUpdateData(TypedDict):
    budget_id: str | None
    updated_by: str


class LinkUpsertData(TypedDict):
    create: LinkCreateData
    update: LinkUpdateData


class DeploymentRows(Protocol):
    async def find_many(self) -> list[DeploymentRow]: ...


class BudgetRows(Protocol):
    async def create(self, *, data: BudgetCreateData) -> BudgetRow: ...

    async def update(self, *, where: Mapping[str, str], data: BudgetUpdateData) -> BudgetRow: ...


class LinkRows(Protocol):
    async def find_unique(
        self, *, where: Mapping[str, str], include: Mapping[str, bool] | None = None
    ) -> LinkRow | None: ...

    async def upsert(
        self,
        *,
        where: Mapping[str, str],
        data: LinkUpsertData,
        include: Mapping[str, bool] | None = None,
    ) -> LinkRow: ...

    async def delete(self, *, where: Mapping[str, str]) -> LinkRow | None: ...


# the two tables and the deployment tags the routes read, all held in memory
class Database:
    def __init__(
        self,
        deployments: list[DeploymentRow],
        budgets: dict[str, BudgetRow],
        links: dict[str, LinkRow],
        effects: list[Effect],
    ) -> None:
        self.budgets = budgets
        self.links = links
        self.effects = effects
        self.litellm_proxymodeltable: DeploymentRows = DeploymentRowsTable(deployments)
        self.litellm_budgettable: BudgetRows = BudgetRowsTable(self)
        self.litellm_modelaccessgroupbudgettable: LinkRows = LinkRowsTable(self)


class DeploymentRowsTable(DeploymentRows):
    def __init__(self, rows: list[DeploymentRow]) -> None:
        self.rows = rows

    @override
    async def find_many(self) -> list[DeploymentRow]:
        return list(self.rows)


def joined(link: LinkRow, budgets: Mapping[str, BudgetRow]) -> LinkRow:
    budget = None if link.budget_id is None else budgets.get(link.budget_id)
    return LinkRow(
        link.access_group_name,
        link.spend,
        link.budget_id,
        link.created_by,
        link.updated_by,
        budget,
    )


class BudgetRowsTable(BudgetRows):
    def __init__(self, database: Database) -> None:
        self.database = database

    @override
    async def create(self, *, data: BudgetCreateData) -> BudgetRow:
        budget = BudgetRow(
            "budget-created",
            data.get("max_budget"),
            data.get("soft_budget"),
            data.get("budget_duration"),
            None,
        )
        self.database.budgets[budget.budget_id] = budget
        effect = BudgetCreateEffect(
            kind="budget_create",
            budget_id=budget.budget_id,
            created_by=data["created_by"],
            updated_by=data["updated_by"],
            max_budget=data.get("max_budget"),
            soft_budget=data.get("soft_budget"),
            budget_duration=data.get("budget_duration"),
        )
        self.database.effects.append(effect)
        return budget

    @override
    async def update(self, *, where: Mapping[str, str], data: BudgetUpdateData) -> BudgetRow:
        budget = self.database.budgets[where["budget_id"]]
        max_budget = data.get("max_budget")
        if max_budget is not None:
            budget.max_budget = max_budget
        soft_budget = data.get("soft_budget")
        if soft_budget is not None:
            budget.soft_budget = soft_budget
        budget_duration = data.get("budget_duration")
        if budget_duration is not None:
            budget.budget_duration = budget_duration
        reset_value = data.get("budget_reset_at")
        reset: str | None = None
        if reset_value is not None:
            reset = reset_value.isoformat().replace("+00:00", "Z")
            budget.budget_reset_at = reset
        effect = BudgetUpdateEffect(
            kind="budget_update",
            budget_id=budget.budget_id,
            updated_by=data["updated_by"],
            max_budget=data.get("max_budget"),
            soft_budget=data.get("soft_budget"),
            budget_duration=data.get("budget_duration"),
            budget_reset_at=reset,
        )
        self.database.effects.append(effect)
        return budget


class LinkRowsTable(LinkRows):
    def __init__(self, database: Database) -> None:
        self.database = database

    @override
    async def find_unique(
        self, *, where: Mapping[str, str], include: Mapping[str, bool] | None = None
    ) -> LinkRow | None:
        del include
        link = self.database.links.get(where["access_group_name"])
        if link is None:
            return None
        return joined(link, self.database.budgets)

    @override
    async def upsert(
        self,
        *,
        where: Mapping[str, str],
        data: LinkUpsertData,
        include: Mapping[str, bool] | None = None,
    ) -> LinkRow:
        del include
        name = where["access_group_name"]
        create = data["create"]
        update = data["update"]
        link = self.database.links.get(name)
        if link is None:
            link = LinkRow(
                name,
                0.0,
                update["budget_id"],
                create["created_by"],
                create["updated_by"],
                None,
            )
            self.database.links[name] = link
        else:
            link.budget_id = update["budget_id"]
            link.updated_by = update["updated_by"]
        effect = LinkUpsertEffect(
            kind="link_upsert",
            access_group_name=name,
            create_budget_id=create["budget_id"],
            create_created_by=create["created_by"],
            create_updated_by=create["updated_by"],
            update_budget_id=update["budget_id"],
            update_updated_by=update["updated_by"],
        )
        self.database.effects.append(effect)
        return joined(link, self.database.budgets)

    @override
    async def delete(self, *, where: Mapping[str, str]) -> LinkRow | None:
        link = self.database.links.pop(where["access_group_name"], None)
        if link is None:
            return None
        effect = LinkDeleteEffect(kind="link_delete", access_group_name=link.access_group_name)
        self.database.effects.append(effect)
        return joined(link, self.database.budgets)


# the client the routes reach as prisma_client.db, answering from the in-memory tables
class FakePrisma(PrismaClient):
    def __init__(self, database: Database) -> None:
        self.db = PrismaWrapper(database)
