import json
import logging
from collections.abc import Mapping
from types import ModuleType
from typing import Final

from litellm.proxy.management_helpers.auto_router_permissions import MemberAutoRouterWrite
from pydantic import JsonValue

from .wire import AuditReport, FLAG, Input, JSON_OBJECT, StoredInput, TEXT

ADMIN_NAME: Final = "default_user_id"
READ_FAILURE: Final = "the row read failed"
WRITE_FAILURE: Final = "the write failed"


class FakeRow:
    model_id: str
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue]
    blocked: bool
    updated_by: str

    def __init__(self, stored: StoredInput) -> None:
        self.model_id = "m-1"
        self.model_name = stored["model_name"]
        self.litellm_params = dict(stored["litellm_params"])
        self.model_info = dict(stored["model_info"])
        self.blocked = stored["blocked"]
        self.updated_by = "seed"

    def model_dump(self, *, exclude_none: bool = False) -> dict[str, JsonValue]:
        dumped: dict[str, JsonValue] = {
            "model_id": self.model_id,
            "model_name": self.model_name,
            "litellm_params": self.litellm_params,
            "model_info": self.model_info,
            "blocked": self.blocked,
            "created_by": "seed",
            "updated_by": self.updated_by,
        }
        if not exclude_none:
            dumped["created_at"] = None
            dumped["updated_at"] = None
        return dumped

    def model_dump_json(self, *, exclude_none: bool = False) -> str:
        dump = self.model_dump(exclude_none=exclude_none)
        dump.pop("created_at", None)
        dump.pop("updated_at", None)
        return json.dumps(dump)


class FakeModelTable:
    row: FakeRow | None
    read_failure: bool
    write_failure: bool

    def __init__(self, row: FakeRow | None, *, read_failure: bool, write_failure: bool) -> None:
        self.row = row
        self.read_failure = read_failure
        self.write_failure = write_failure

    async def find_unique(self, *, where: Mapping[str, str]) -> FakeRow | None:
        del where
        if self.read_failure:
            raise RuntimeError(READ_FAILURE)
        return self.row

    async def update(
        self, *, where: Mapping[str, str], data: Mapping[str, JsonValue]
    ) -> FakeRow | None:
        del where
        if self.write_failure:
            raise RuntimeError(WRITE_FAILURE)
        if self.row is None:
            return None
        for key, value in data.items():
            if key == "litellm_params":
                self.row.litellm_params = JSON_OBJECT.validate_json(TEXT.validate_python(value))
            elif key == "model_info":
                self.row.model_info = JSON_OBJECT.validate_json(TEXT.validate_python(value))
            elif key == "model_name":
                self.row.model_name = TEXT.validate_python(value)
            elif key == "blocked":
                self.row.blocked = FLAG.validate_python(value)
            elif key == "updated_by":
                self.row.updated_by = TEXT.validate_python(value)
        return self.row


class FakeDatabase:
    litellm_proxymodeltable: FakeModelTable

    def __init__(self, table: FakeModelTable) -> None:
        self.litellm_proxymodeltable = table


class FakePrismaClient:
    db: FakeDatabase

    def __init__(self, table: FakeModelTable) -> None:
        self.db = FakeDatabase(table)


class FakeRouter:
    model_ids: list[str]

    def __init__(self, model_ids: list[str]) -> None:
        self.model_ids = model_ids

    def get_deployment(self, *, model_id: str) -> dict[str, str] | None:
        if model_id in self.model_ids:
            return {"model_id": model_id}
        return None


class ProxyServer(ModuleType):
    prisma_client: FakePrismaClient | None = None
    llm_router: FakeRouter | None = None
    store_model_in_db: bool = False
    premium_user: bool = False
    litellm_proxy_admin_name: str = ADMIN_NAME
    user_api_key_cache: None = None
    master_key: str | None = None
    verbose_proxy_logger: logging.Logger | None = None
    proxy_logging_obj: logging.Logger | None = None


class DummyMemberWrite(MemberAutoRouterWrite):
    def __init__(self) -> None:
        pass


class Recorder:
    renames: list[list[str]]
    audits: list[AuditReport]
    reloads: int

    def __init__(self) -> None:
        self.renames = []
        self.audits = []
        self.reloads = 0


class Collaborators:
    input: Input
    recorder: Recorder
    table: FakeModelTable

    def __init__(self, input_value: Input, recorder: Recorder, table: FakeModelTable) -> None:
        self.input = input_value
        self.recorder = recorder
        self.table = table
