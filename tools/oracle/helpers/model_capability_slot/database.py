import asyncio
from collections.abc import AsyncGenerator, Mapping
from contextlib import asynccontextmanager
from dataclasses import dataclass
from datetime import datetime, timedelta
from typing import Final, Literal

import litellm
from fastapi import HTTPException
from pydantic import BaseModel, JsonValue

LOCK_KEY: Final = 5_872_301

Scenario = Literal[
    "success", "plain", "missing_team", "missing_catalog", "team_denied",
    "dependency_denied", "create_conflict", "update", "stale", "foreign_owner",
    "foreign_team", "missing_row", "write_failure", "concurrent",
]


class Row(BaseModel):
    model_id: str = "router-1"
    model_name: str = "router"
    litellm_params: dict[str, JsonValue] = {"model": "auto_router"}
    model_info: dict[str, JsonValue] = {"id": "router-1", "team_id": "team"}
    created_by: str = "actor"
    updated_at: datetime | None = None


class Team(BaseModel):
    team_id: str = "team"


@dataclass
class Table:
    scenario: Scenario
    events: list[str]
    rows: list[Row]

    async def find_many(self, *, where: Mapping[str, str]) -> list[Row]:
        del where
        self.events.append("names")
        return self.rows.copy()

    async def find_unique(self, *, where: Mapping[str, str]) -> Row | None:
        del where
        self.events.append("model")
        return next(iter(self.rows), None)

    async def create(self, *, data: Mapping[str, str]) -> Row:
        del data
        self.events.append("write")
        row = Row()
        self.rows.append(row)
        if self.scenario == "write_failure":
            raise HTTPException(status_code=500)
        return row


@dataclass
class TeamTable:
    scenario: Scenario
    events: list[str]

    async def find_unique(
        self, *, where: Mapping[str, str], include: Mapping[str, bool]
    ) -> Team | None:
        del where, include
        self.events.append("team")
        return None if self.scenario == "missing_team" else Team()


@dataclass
class Database:
    litellm_proxymodeltable: Table
    litellm_teamtable: TeamTable
    lock: asyncio.Lock

    @asynccontextmanager
    async def tx(self, *, timeout: timedelta) -> AsyncGenerator["Database", None]:  # noqa: ASYNC109  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L214
        if timeout != timedelta(seconds=30):
            raise ValueError("unexpected transaction timeout")
        async with self.lock:
            table = self.litellm_proxymodeltable
            before = table.rows.copy()
            table.events.append("begin")
            try:
                yield self
            except HTTPException:
                table.rows[:] = before
                table.events.append("rollback")
                raise
            else:
                table.events.append("commit")

    async def query_raw(self, query: str, *args: int | str) -> list[dict[str, JsonValue]]:
        if "pg_advisory_xact_lock" in query:
            if args != (LOCK_KEY,):
                raise ValueError("unexpected advisory key")
            self.litellm_proxymodeltable.events.append("advisory")
        else:
            self.litellm_proxymodeltable.events.append("row_lock")
        await asyncio.sleep(0)
        return []


@dataclass
class Client:
    db: Database


class TeamRepository:
    table: TeamTable

    def __init__(self, client: Client) -> None:
        self.table = client.db.litellm_teamtable


class ModelRepository:
    table: Table

    def __init__(self, client: Client) -> None:
        self.table = client.db.litellm_proxymodeltable


def seed(scenario: Scenario) -> list[Row]:
    if scenario not in {"create_conflict", "update", "stale", "foreign_owner", "foreign_team"}:
        return []
    row = Row()
    if scenario == "foreign_owner":
        row.created_by = "someone-else"
    if scenario == "foreign_team":
        row.model_info = {"team_id": "other"}
    if scenario == "stale":
        row.updated_at = datetime.fromisoformat("2026-01-01T00:00:00")
    return [row]


litellm.suppress_debug_info = True
