import asyncio
import logging
import sys
from collections.abc import AsyncGenerator, Generator
from contextlib import asynccontextmanager, contextmanager
from typing import Final, Literal

from fastapi import HTTPException
from litellm.proxy._types import (
    LitellmUserRoles,
    ProxyException,
    ReconcileOutcome,
    UserAPIKeyAuth,
)
from litellm.proxy.management_endpoints import model_management_endpoints as endpoints
from pydantic import JsonValue, TypeAdapter

from .fakes import (
    Collaborators,
    DummyMemberWrite,
    FakeModelTable,
    FakePrismaClient,
    FakeRouter,
    FakeRow,
    ProxyServer,
    Recorder,
)
from .reporting import http_error_report, model_name_of, proxy_error_report, row_report
from .wire import OPTIONAL_TEXT, PATCH_ADAPTER, TEXT, AuditReport, ErrorReport, Input, Report

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
HELPER_LOGGER: Final = logging.getLogger("betterlite.oracle.b835")
HELPER_LOGGER.addHandler(logging.NullHandler())
HELPER_LOGGER.propagate = False
DENIAL_MESSAGE: Final = "User does not have permission to make this model call. Your role=internal_user. You can only make model calls if you are a PROXY_ADMIN or if you are a team admin, by specifying a team_id in the model_info."  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L2163


class Fakes(Collaborators):
    async def authorize(self, **arguments: JsonValue) -> Literal[True] | DummyMemberWrite:
        del arguments
        if self.input["denial"] == "unauthorized":
            detail: dict[str, str] = {"error": DENIAL_MESSAGE}
            raise HTTPException(status_code=403, detail=detail)
        if self.input["member"]:
            return DummyMemberWrite()
        return True

    async def credential_name(self, *arguments: JsonValue) -> None:
        del arguments

    async def clear_cache(self) -> ReconcileOutcome:
        self.recorder.reloads += 1
        desired: frozenset[str] = frozenset(["m-1"])
        live: frozenset[str] = desired if self.input["reload"] == "live" else frozenset()
        return ReconcileOutcome(still_desired=desired, live_after=live)

    def live_snapshot(self) -> frozenset[str]:
        return frozenset()

    async def rename(self, **arguments: JsonValue) -> None:
        model_id = TEXT.validate_python(arguments.get("model_id"))
        old_name = TEXT.validate_python(arguments.get("old_name"))
        new_name = TEXT.validate_python(arguments.get("new_name"))
        called = [model_id, old_name, new_name]
        if self.recorder.renames and self.recorder.renames[-1] == called:
            return
        self.recorder.renames.append(called)

    async def audit(self, **arguments: JsonValue) -> None:
        self.recorder.audits.append(
            AuditReport(
                called=True,
                changed_by=OPTIONAL_TEXT.validate_python(arguments.get("litellm_changed_by")),
                before_model_name=model_name_of(
                    OPTIONAL_TEXT.validate_python(arguments.get("before_value"))
                ),
                after_model_name=model_name_of(
                    OPTIONAL_TEXT.validate_python(arguments.get("after_value"))
                ),
            )
        )

    @asynccontextmanager
    async def slot(self, *args: JsonValue, **kwargs: JsonValue) -> AsyncGenerator[FakeModelTable]:
        del args, kwargs
        yield self.table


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
    patch_data = PATCH_ADAPTER.validate_python(input_value["patch"])
    auth = UserAPIKeyAuth(
        user_id=input_value["user_id"],
        user_role=LitellmUserRoles.PROXY_ADMIN
        if input_value["user_role"] == "admin"
        else LitellmUserRoles.INTERNAL_USER,
    )
    raised: ErrorReport | None = None
    with fake_proxy(fakes):
        # The runner starts one Python process per oracle call, so the fakes stay installed for it.
        endpoints._auto_router_capability_slot = fakes.slot  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L520
        endpoints.clear_cache = fakes.clear_cache
        endpoints.live_model_ids_snapshot = fakes.live_snapshot
        endpoints.create_object_audit_log = fakes.audit  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/audit_logs.py#L162
        endpoints.sync_access_groups_for_renamed_model = fakes.rename  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/access_group_model_sync.py#L92
        endpoints.sync_model_allowlists_for_renamed_model = fakes.rename  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/model_allowlist_rename_sync.py#L89
        endpoints._raise_on_invalid_credential_name = fakes.credential_name  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L355
        endpoints.ModelManagementAuthChecks.can_user_make_model_call = fakes.authorize  # type: ignore[method-assign, assignment]  # pyright: ignore[reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L2100
        try:
            await endpoints.patch_model("m-1", patch_data, auth)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L1093
        except HTTPException as caught:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L1126
            raised = http_error_report(caught)
        except ProxyException as caught:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            raised = proxy_error_report(caught)
        # patch_model schedules its audit event on this loop; let that task run before the report.
        await asyncio.sleep(0)
    audit = AuditReport(
        called=False, changed_by=None, before_model_name=None, after_model_name=None
    )
    if recorder.audits:
        audit = recorder.audits[-1]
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
