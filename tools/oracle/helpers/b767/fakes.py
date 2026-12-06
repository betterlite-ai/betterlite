from datetime import datetime, timedelta, timezone
from typing import Final, Literal, Self, TypedDict

from pydantic import JsonValue, TypeAdapter

Route = Literal["create", "update", "delete", "list", "info"]

BASE: Final = datetime(2026, 1, 1, tzinfo=timezone.utc)
HOUR: Final = timedelta(hours=1)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
OPTIONAL_TEXT: Final[TypeAdapter[str | None]] = TypeAdapter(str | None)
ACTIVE: Final[TypeAdapter[bool]] = TypeAdapter(bool)
MOMENT: Final[TypeAdapter[datetime]] = TypeAdapter(datetime)


class Caller(TypedDict):
    user_id: str
    user_role: str


class Row(TypedDict):
    id: str
    jwt_issuer: str
    jwt_claim_name: str
    jwt_claim_value: str
    token: str
    description: str | None
    is_active: bool
    created_at: str | None
    updated_at: str | None
    created_by: str | None
    updated_by: str | None


class Call(TypedDict):
    route: Route
    body: JsonValue
    query: dict[str, str]
    rows: list[Row] | None
    caller: Caller
    failure: str | None
    failure_kind: str | None
    cache_failure: bool


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    status: int
    body: JsonValue
    database: JsonValue
    calls: list[str]
    evictions: list[str]


class StoreFailureError(Exception):
    pass


class CacheUnavailableError(Exception):
    pass


def moment(text: str | None) -> datetime:
    if text is None:
        return BASE
    return MOMENT.validate_python(text)


class StoreRow:
    id: str
    jwt_issuer: str
    jwt_claim_name: str
    jwt_claim_value: str
    token: str
    description: str | None
    is_active: bool
    created_at: datetime
    updated_at: datetime
    created_by: str | None
    updated_by: str | None

    def __init__(self, row: Row) -> None:
        self.id = row["id"]
        self.jwt_issuer = row["jwt_issuer"]
        self.jwt_claim_name = row["jwt_claim_name"]
        self.jwt_claim_value = row["jwt_claim_value"]
        self.token = row["token"]
        self.description = row["description"]
        self.is_active = row["is_active"]
        self.created_at = moment(row["created_at"])
        self.updated_at = moment(row["updated_at"])
        self.created_by = row["created_by"]
        self.updated_by = row["updated_by"]

    def __lt__(self, other: Self) -> bool:
        return self.created_at < other.created_at


class FakeTable:
    def __init__(self, rows: list[StoreRow], failure: str | None, kind: str | None) -> None:
        self.rows = rows
        self.failure = failure
        self.kind = kind
        self.events: list[str] = []
        self.clock = 1

    def fail_with(self, operation: str) -> None:
        if self.failure != operation:
            return
        if self.kind == "unique":
            raise StoreFailureError(
                "Unique constraint failed on the fields: (`jwt_issuer`,`jwt_claim_name`,`jwt_claim_value`)"
            )
        if self.kind == "foreign":
            raise StoreFailureError("Foreign key constraint failed on the field: `token`")
        if self.kind is not None and self.kind != "database":
            raise ValueError(f"unknown failure kind {self.kind}")
        raise StoreFailureError("connection reset by peer")

    def find(self, row_id: str) -> StoreRow | None:
        for row in self.rows:
            if row.id == row_id:
                return row
        return None

    def next_stamp(self) -> datetime:
        stamp = BASE + timedelta(hours=self.clock)
        self.clock += 1
        return stamp

    async def create(self, *, data: dict[str, JsonValue]) -> StoreRow:
        self.events.append("create")
        self.fail_with("create")
        stamp = self.next_stamp()
        row: Row = {
            "id": f"created-{self.clock}",
            "jwt_issuer": TEXT.validate_python(data["jwt_issuer"]),
            "jwt_claim_name": TEXT.validate_python(data["jwt_claim_name"]),
            "jwt_claim_value": TEXT.validate_python(data["jwt_claim_value"]),
            "token": TEXT.validate_python(data["token"]),
            "description": OPTIONAL_TEXT.validate_python(data.get("description")),
            "is_active": True,
            "created_at": stamp.isoformat(),
            "updated_at": stamp.isoformat(),
            "created_by": OPTIONAL_TEXT.validate_python(data["created_by"]),
            "updated_by": OPTIONAL_TEXT.validate_python(data["updated_by"]),
        }
        stored = StoreRow(row)
        self.rows.append(stored)
        return stored

    async def find_unique(self, *, where: dict[str, str]) -> StoreRow | None:
        self.events.append("find_unique")
        self.fail_with("find_unique")
        row = self.find(where["id"])
        if row is None:
            return None
        detached: Row = {
            "id": row.id,
            "jwt_issuer": row.jwt_issuer,
            "jwt_claim_name": row.jwt_claim_name,
            "jwt_claim_value": row.jwt_claim_value,
            "token": row.token,
            "description": row.description,
            "is_active": row.is_active,
            "created_at": row.created_at.isoformat(),
            "updated_at": row.updated_at.isoformat(),
            "created_by": row.created_by,
            "updated_by": row.updated_by,
        }
        return StoreRow(detached)

    async def update(self, *, where: dict[str, str], data: dict[str, JsonValue]) -> StoreRow | None:
        self.events.append("update")
        self.fail_with("update")
        row = self.find(where["id"])
        if row is None:
            return None
        if "is_active" in data and data["is_active"] is None:
            raise StoreFailureError(
                'null value in column "is_active" of relation "LiteLLM_JWTKeyMapping" violates not-null constraint'
            )
        if "jwt_issuer" in data:
            row.jwt_issuer = TEXT.validate_python(data["jwt_issuer"])
        if "description" in data:
            row.description = OPTIONAL_TEXT.validate_python(data["description"])
        if "is_active" in data:
            row.is_active = ACTIVE.validate_python(data["is_active"])
        if "token" in data:
            row.token = TEXT.validate_python(data["token"])
        row.updated_by = OPTIONAL_TEXT.validate_python(data["updated_by"])
        row.updated_at += HOUR
        return row

    async def delete(self, *, where: dict[str, str]) -> StoreRow | None:
        self.events.append("delete")
        self.fail_with("delete")
        row = self.find(where["id"])
        if row is None:
            return None
        self.rows.remove(row)
        return row

    async def find_many(self, *, skip: int, take: int, order: dict[str, str]) -> list[StoreRow]:
        self.events.append("find_many")
        self.fail_with("find_many")
        if order != {"created_at": "desc"}:
            raise ValueError("the fake table only orders by created_at descending")
        return sorted(self.rows, reverse=True)[skip : skip + take]

    async def count(self) -> int:
        self.events.append("count")
        self.fail_with("count")
        return len(self.rows)


class FakeDb:
    def __init__(self, table: FakeTable) -> None:
        self.litellm_jwtkeymapping = table


class FakePrisma:
    def __init__(self, table: FakeTable) -> None:
        self.db = FakeDb(table)


class Evictions:
    def __init__(self, failing: bool) -> None:
        self.keys: list[str] = []
        self.failing = failing

    async def async_delete_cache(self, key: str) -> None:
        self.keys.append(key)
        if self.failing:
            raise CacheUnavailableError("the auth cache is unavailable")


def snapshot(row: StoreRow) -> dict[str, JsonValue]:
    return {
        "jwt_issuer": row.jwt_issuer,
        "jwt_claim_name": row.jwt_claim_name,
        "jwt_claim_value": row.jwt_claim_value,
        "token": row.token,
        "description": row.description,
        "is_active": row.is_active,
        "created_by": row.created_by,
        "updated_by": row.updated_by,
    }
