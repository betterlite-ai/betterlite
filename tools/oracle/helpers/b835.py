import asyncio
import json
import logging
import sys
from collections.abc import AsyncIterator, Generator, Mapping
from contextlib import ExitStack, asynccontextmanager, contextmanager
from types import ModuleType
from typing import Final, NotRequired, TypedDict, cast
from unittest.mock import patch

from fastapi import HTTPException
from litellm.proxy._types import (
    LitellmUserRoles,
    ProxyException,
    ReconcileOutcome,
    UserAPIKeyAuth,
)
from litellm.proxy.management_endpoints import model_management_endpoints as endpoints
from litellm.types.router import updateDeployment
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ADMIN_NAME: Final = "default_user_id"
HELPER_LOGGER: Final = logging.getLogger("betterlite.oracle.b835")
HELPER_LOGGER.addHandler(logging.NullHandler())
HELPER_LOGGER.propagate = False
REPORTED_PARAMS: Final = ("api_base", "litellm_credential_name", "max_tokens", "model", "temperature", "tpm")
READ_FAILURE: Final = "the row read failed"
WRITE_FAILURE: Final = "the write failed"


class StoredInput(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue]
    blocked: bool


class Input(TypedDict):
    stored: NotRequired[StoredInput | None]
    patch: dict[str, JsonValue]
    user_id: str | None
    user_role: str
    database: str
    storage: str
    config_model_ids: list[str]
    member: bool
    denial: str
    reload: str
    failure: str


class CredentialReport(TypedDict):
    present: bool
    unchanged: bool


class RowReport(TypedDict):
    model_name: str
    blocked: bool
    model_info: dict[str, JsonValue]
    params: list[str]
    credential: CredentialReport
    updated_by: str


class ErrorReport(TypedDict):
    kind: str
    status: int
    type: str | None
    param: str | None
    message: str


class AuditReport(TypedDict):
    called: bool
    changed_by: str | None
    before_model_name: str | None
    after_model_name: str | None


class Report(TypedDict):
    row: RowReport | None
    stored: RowReport | None
    error: ErrorReport | None
    rename: list[list[str]]
    audit: AuditReport
    reload_calls: int


JSON_OBJECT: Final = TypeAdapter(dict[str, JsonValue])
PATCH_TYPE: Final = TypeAdapter(updateDeployment)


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
                self.row.litellm_params = JSON_OBJECT.validate_json(cast(str, value))
            elif key == "model_info":
                self.row.model_info = JSON_OBJECT.validate_json(cast(str, value))
            elif key == "model_name":
                self.row.model_name = cast(str, value)
            elif key == "blocked":
                self.row.blocked = cast(bool, value)
            elif key == "updated_by":
                self.row.updated_by = cast(str, value)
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


class DummyMemberWrite:
    pass


class Recorder:
    renames: list[list[str]]
    audits: list[AuditReport]
    reloads: int

    def __init__(self) -> None:
        self.renames = []
        self.audits = []
        self.reloads = 0


class Fakes:
    input: Input
    recorder: Recorder
    table: FakeModelTable

    def __init__(self, input_value: Input, recorder: Recorder, table: FakeModelTable) -> None:
        self.input = input_value
        self.recorder = recorder
        self.table = table

    async def authorize(self, **arguments: object) -> bool | DummyMemberWrite:
        del arguments
        if self.input["denial"] == "unauthorized":
            raise HTTPException(
                status_code=403,
                detail={
                    "error": "User does not have permission to make this model call. Your role=internal_user. You can only make model calls if you are a PROXY_ADMIN or if you are a team admin, by specifying a team_id in the model_info."
                },
            )
        if self.input["member"]:
            return DummyMemberWrite()
        return True

    async def credential_name(self, *arguments: object) -> None:
        if self.input["denial"] != "credential_missing":
            return
        name = "ghost-credential"
        params = self.input["patch"].get("litellm_params")
        if isinstance(params, dict):
            supplied = params.get("litellm_credential_name")
            if isinstance(supplied, str):
                name = supplied
        raise ProxyException(
            message=f"Credential '{name}' not found. Create it via /credentials before attaching it to a model.",
            type="validation_error",
            code=400,
            param="litellm_credential_name",
        )

    async def clear_cache(self) -> ReconcileOutcome:
        self.recorder.reloads += 1
        desired: frozenset[str] = frozenset(["m-1"])
        live: frozenset[str] = desired if self.input["reload"] == "live" else frozenset()
        return ReconcileOutcome(still_desired=desired, live_after=live)

    def live_snapshot(self) -> frozenset[str]:
        return frozenset()

    async def rename(self, **arguments: object) -> None:
        called = [
            str(arguments.get("model_id")),
            str(arguments.get("old_name")),
            str(arguments.get("new_name")),
        ]
        if self.recorder.renames and self.recorder.renames[-1] == called:
            return
        self.recorder.renames.append(called)

    async def audit(self, **arguments: object) -> None:
        self.recorder.audits.append(
            AuditReport(
                called=True,
                changed_by=cast(str | None, arguments.get("litellm_changed_by")),
                before_model_name=model_name_of(arguments.get("before_value")),
                after_model_name=model_name_of(arguments.get("after_value")),
            )
        )

    @asynccontextmanager
    async def slot(self, prisma_client: object, **arguments: object) -> AsyncIterator[FakeModelTable]:
        del prisma_client, arguments
        yield self.table


def model_name_of(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    parsed: object = json.loads(value)
    if isinstance(parsed, dict):
        name = cast(Mapping[str, object], parsed).get("model_name")
        if isinstance(name, str):
            return name
    return None


def row_report(row: FakeRow | None, stored: StoredInput | None) -> RowReport | None:
    if row is None:
        return None
    unchanged = False
    if stored is not None:
        before = stored["litellm_params"].get("litellm_credential_name")
        unchanged = before == row.litellm_params.get("litellm_credential_name")
    present = "litellm_credential_name" in row.litellm_params
    return RowReport(
        model_name=row.model_name,
        blocked=row.blocked,
        model_info={key: value for key, value in row.model_info.items() if key != "id"},
        params=sorted(key for key in row.litellm_params if key in REPORTED_PARAMS),
        credential=CredentialReport(present=present, unchanged=unchanged),
        updated_by=row.updated_by,
    )


def http_message(raised: HTTPException) -> str:
    detail: object = raised.detail
    if isinstance(detail, dict):
        carried = cast(Mapping[str, object], detail).get("error")
        return str(carried)
    return str(detail)


def failure_report(raised: BaseException) -> ErrorReport:
    if isinstance(raised, HTTPException):
        return ErrorReport(
            kind="http",
            status=raised.status_code,
            type=None,
            param=None,
            message=http_message(raised),
        )
    proxy: Final = raised
    if not isinstance(proxy, ProxyException):
        raise proxy
    code = str(proxy.code)
    return ErrorReport(
        kind="proxy",
        status=int(code) if code.isdigit() else 0,
        type=proxy.type,
        param=proxy.param,
        message=proxy.message,
    )


@contextmanager
def fake_proxy(fakes: Fakes) -> Generator[None]:
    server = ProxyServer(PROXY_MODULE)
    connected = fakes.input["database"] == "connected"
    server.prisma_client = FakePrismaClient(fakes.table) if connected else None
    server.llm_router = FakeRouter(fakes.input["config_model_ids"])
    server.store_model_in_db = fakes.input["storage"] == "enabled"
    server.master_key = "sk-oracle-b835"
    server.verbose_proxy_logger = HELPER_LOGGER
    server.proxy_logging_obj = HELPER_LOGGER
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = server
    try:
        yield
    finally:
        if saved is None:
            sys.modules.pop(PROXY_MODULE, None)
        else:
            sys.modules[PROXY_MODULE] = saved


@contextmanager
def endpoint_patches(fakes: Fakes) -> Generator[None]:
    replacements: Final[list[tuple[object, str, object]]] = [
        (endpoints, "MemberAutoRouterWrite", DummyMemberWrite),
        (endpoints, "_auto_router_capability_slot", fakes.slot),
        (endpoints, "clear_cache", fakes.clear_cache),
        (endpoints, "live_model_ids_snapshot", fakes.live_snapshot),
        (endpoints, "create_object_audit_log", fakes.audit),
        (endpoints, "sync_access_groups_for_renamed_model", fakes.rename),
        (endpoints, "sync_model_allowlists_for_renamed_model", fakes.rename),
        (endpoints, "_raise_on_invalid_credential_name", fakes.credential_name),
        (endpoints.ModelManagementAuthChecks, "can_user_make_model_call", fakes.authorize),
    ]
    with ExitStack() as stack:
        for target, name, value in replacements:
            stack.enter_context(patch.object(target, name, value))
        yield


async def answer(input_value: Input) -> Report:
    stored = input_value.get("stored")
    failure = input_value["failure"]
    table = FakeModelTable(
        FakeRow(stored) if stored is not None else None,
        read_failure=failure == "read",
        write_failure=failure == "write",
    )
    recorder = Recorder()
    fakes = Fakes(input_value, recorder, table)
    patch_data = PATCH_TYPE.validate_python(input_value["patch"])
    auth = UserAPIKeyAuth(
        user_id=input_value["user_id"],
        user_role=LitellmUserRoles.PROXY_ADMIN
        if input_value["user_role"] == "admin"
        else LitellmUserRoles.INTERNAL_USER,
    )
    raised: ErrorReport | None = None
    with fake_proxy(fakes), endpoint_patches(fakes):
        try:
            await endpoints.patch_model("m-1", patch_data, auth)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L1093
        except (HTTPException, ProxyException) as caught:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            raised = failure_report(caught)
        await asyncio.sleep(0)
    audit = (
        recorder.audits[-1]
        if recorder.audits
        else AuditReport(called=False, changed_by=None, before_model_name=None, after_model_name=None)
    )
    return Report(
        row=row_report(table.row, stored),
        stored=row_report(FakeRow(stored), stored) if stored is not None else None,
        error=raised,
        rename=recorder.renames,
        audit=audit,
        reload_calls=recorder.reloads,
    )


def run(input_value: Input) -> Report:
    parsed = TypeAdapter(Input).validate_python(input_value)
    return asyncio.run(answer(parsed))
