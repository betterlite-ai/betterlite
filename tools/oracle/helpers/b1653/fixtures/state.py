import json
import sys
import types
from collections.abc import Awaitable, Callable, Coroutine, Mapping
from typing import Final, Protocol, cast

from litellm.proxy import proxy_server as real_proxy_server
from litellm.proxy._types import LiteLLM_AuditLogs
from litellm.proxy.management_endpoints import coordination_redis_endpoints as endpoints
from litellm.proxy.management_helpers import audit_logs
from litellm.proxy.proxy_server import ProxyConfig
from pydantic import JsonValue, TypeAdapter

from b1653.wire import JSON, AuditData, Call, Probe

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
GENERAL_SETTINGS: Final = "general_settings"
AUDIT_DATA: Final = TypeAdapter(AuditData)

real_proxy_server.user_config_file_path = "/config.yaml"

ENVIRONMENT_TARGET: Final = real_proxy_server._environment_has_redis_connection_target  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L4894-L4907


class EndpointsHooks(Protocol):
    invalidate_config_param: Callable[[str], Awaitable[None]]


class AuditHooks(Protocol):
    create_audit_log_for_update: Callable[[LiteLLM_AuditLogs], Awaitable[None]]
    is_audit_logging_enabled: Callable[[bool | None], bool]


ENDPOINTS: Final = cast(EndpointsHooks, endpoints)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/coordination_redis_endpoints.py#L39
AUDIT: Final = cast(AuditHooks, audit_logs)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/audit_logs.py#L207


class CaseRecord:
    def __init__(self, name: str, value: str) -> None:
        self.param_name = name
        self.param_value = value


class CaseTable:
    def __init__(self, row: JsonValue | None) -> None:
        self.rows: dict[str, str] = {}
        if row is not None:
            self.rows[GENERAL_SETTINGS] = json.dumps(row)
        self.written: JsonValue | None = None

    async def find_unique(self, *, where: dict[str, str]) -> CaseRecord | None:
        name = where["param_name"]
        if name not in self.rows:
            return None
        return CaseRecord(name, self.rows[name])

    async def upsert(self, *, where: dict[str, str], data: dict[str, dict[str, str]]) -> CaseRecord:
        name = where["param_name"]
        text = data["update"]["param_value"]
        self.rows[name] = text
        self.written = JSON.validate_json(text)
        return CaseRecord(name, text)


class CasePrisma:
    def __init__(self, table: CaseTable) -> None:
        namespace = types.SimpleNamespace(litellm_config=table)
        self.db = namespace
        self.writer_db = namespace


class ProbeCounts:
    def __init__(self) -> None:
        self.built = 0
        self.pinged = 0
        self.disconnected = 0


class CaseRedis:
    def __init__(self, plan: Probe, message: str, counts: ProbeCounts) -> None:
        self.plan = plan
        self.message = message
        self.counts = counts
        self.closed = False

    async def ping(self) -> bool:
        self.counts.pinged += 1
        if self.plan == "error":
            raise RuntimeError(self.message)
        return True

    async def disconnect(self) -> None:
        if self.closed:
            return
        self.closed = True
        self.counts.disconnected += 1


class CaseRun:
    def __init__(self, table: CaseTable, counts: ProbeCounts) -> None:
        self.table = table
        self.counts = counts
        self.audit: list[JsonValue] = []


class Proxy(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: CasePrisma | None = None
        self.store_model_in_db = True
        self.proxy_config: ProxyConfig = ProxyConfig()
        self.litellm_proxy_admin_name = real_proxy_server.litellm_proxy_admin_name
        self.audit_enabled = True
        self.audit: list[JsonValue] = []
        self.invalidated = 0
        self.counts = ProbeCounts()
        self.plan: Probe = "healthy"
        self.message = ""
        self._build_redis_usage_cache = build_redis_usage_cache
        self._environment_has_redis_connection_target = ENVIRONMENT_TARGET


def build_redis_usage_cache(params: Mapping[str, JsonValue]) -> CaseRedis:
    del params
    PROXY.counts.built += 1
    if PROXY.plan == "build_error":
        raise RuntimeError(PROXY.message)
    return CaseRedis(PROXY.plan, PROXY.message, PROXY.counts)


async def count_invalidation(param_name: str) -> None:
    if param_name != GENERAL_SETTINGS:
        raise RuntimeError(f"unexpected config parameter {param_name}")
    PROXY.invalidated += 1


def audit_enabled(store_audit_logs: bool | None = None) -> bool:  # noqa: FBT001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/audit_logs.py#L27
    if store_audit_logs is None:
        return PROXY.audit_enabled
    return store_audit_logs


async def settle() -> None:
    if not PROXY.audit:
        raise RuntimeError("the audit record was appended before the task ran")


def record_audit(request_data: LiteLLM_AuditLogs) -> Coroutine[None, None, None]:
    PROXY.audit.append(audit_row(request_data))
    return settle()


def parsed(text: str | None) -> JsonValue:
    if text is None:
        return None
    return JSON.validate_json(text)


def audit_row(request_data: LiteLLM_AuditLogs) -> dict[str, JsonValue]:
    data = AUDIT_DATA.validate_json(request_data.model_dump_json())
    return {
        "action": data["action"],
        "changed_by": data["changed_by"],
        "changed_by_api_key": data["changed_by_api_key"],
        "table_name": data["table_name"],
        "object_id": data["object_id"],
        "updated_values": parsed(data["updated_values"]),
        "before_value": parsed(data["before_value"]),
    }


def install(call: Call) -> CaseRun:
    use_db = call.get("db")
    db: bool = True if use_db is None else use_db
    stored = call.get("store_model_in_db")
    storage: bool = True if stored is None else stored
    audited = call.get("audit")
    audit: bool = True if audited is None else audited
    probe = call.get("probe")
    plan: Probe = "healthy" if probe is None else probe
    probe_message = call.get("probe_message")
    message = "" if probe_message is None else probe_message
    persisted = call.get("persisted_row")
    file_settings = call.get("file_general_settings")
    settings: dict[str, JsonValue] = {} if file_settings is None else file_settings
    table = CaseTable(persisted)
    counts = ProbeCounts()
    run = CaseRun(table, counts)
    PROXY.prisma_client = CasePrisma(table) if db else None
    PROXY.store_model_in_db = storage
    PROXY.audit_enabled = audit
    PROXY.audit = run.audit
    PROXY.invalidated = 0
    PROXY.counts = counts
    PROXY.plan = plan
    PROXY.message = message
    config = ProxyConfig()
    config.settings.load_yaml(settings)
    config.update_config_state({"general_settings": settings})
    PROXY.proxy_config = config
    return run


PROXY: Final = Proxy(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY
ENDPOINTS.invalidate_config_param = count_invalidation
AUDIT.create_audit_log_for_update = record_audit
AUDIT.is_audit_logging_enabled = audit_enabled
