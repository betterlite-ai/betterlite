import asyncio
from collections.abc import Mapping
from typing import Final, Literal, NamedTuple, NotRequired, TypedDict

from fastapi import HTTPException
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.proxy._types import LiteLLM_JWTAuth, ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import user_api_key_auth
from litellm.proxy.auth.auth_exception_handler import (
    _as_proxy_exception,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L79
)
from litellm.proxy.auth.handle_jwt import JWTHandler
from litellm.proxy.auth.resolvers.store import IdentityStore
from litellm.proxy.auth.user_api_key_auth import (
    _auto_register_jwt_mapping,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L942-L1081
    _PendingAutoRegister,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L923-L939
    _resolve_jwt_to_virtual_key,  # pyright: ignore[reportPrivateUsage, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L1121-L1307
)
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import key_management_endpoints
from litellm.proxy.utils import PrismaClient, ProxyLogging
from opentelemetry.trace import Span
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
MAPPING: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
KEY: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
JsonRow = dict[str, JsonValue]
Write = Literal["ok", "unique", "fail"]
Delete = Literal["ok", "fail"]
KEY_NAMES: Final = ("token", "user_id", "team_id", "org_id", "end_user_id", "api_key")
UNIQUE_CONFLICT: Final = (
    "Unique constraint failed on the fields: (`jwt_issuer`,`jwt_claim_name`,`jwt_claim_value`)"
)
DEFAULT_PLAINTEXT: Final = "sk-auto-registered"


class MappingRow(TypedDict):
    jwt_issuer: str
    jwt_claim_name: str
    jwt_claim_value: str
    token: str
    is_active: NotRequired[bool]


class KeyRow(TypedDict, total=False):
    user_id: str
    team_id: str
    org_id: str
    end_user_id: str


class Validated(TypedDict, total=False):
    team_id: str
    user_id: str
    org_id: str
    end_user_id: str
    agent_id: str


class Scenario(TypedDict):
    fields: NotRequired[JsonRow]
    claims: NotRequired[JsonRow]
    database: NotRequired[bool]
    managed_agent: NotRequired[bool]
    mappings: NotRequired[list[MappingRow]]
    winner: NotRequired[MappingRow]
    cache: NotRequired[dict[str, str]]
    identity: NotRequired[dict[str, KeyRow]]
    validated: NotRequired[Validated]
    mapping_write: NotRequired[Write]
    delete_key: NotRequired[Delete]


class ScriptedError(Exception): ...


class FoundRow(NamedTuple):
    token: str


# the cache the scenario seeds; every read and write is an event, as on the Rust side
class ScriptedMemory(InMemoryCache):
    def __init__(
        self, values: dict[str, str], keys: dict[str, KeyRow], events: list[JsonValue]
    ) -> None:
        super().__init__()
        self.values = values
        self.keys = keys
        self.events = events

    @override
    def get_cache(self, key: str, **_kwargs: JsonValue) -> JsonValue:
        self.events.append(f"cache get {key}")
        return self.values.get(key)

    @override
    def set_cache(self, key: str, value: JsonValue, **kwargs: JsonValue) -> None:
        rendered = TEXT.validate_python(value)
        self.events.append(f"cache set {key} {rendered} ttl {kwargs['ttl']}")
        self.values[key] = rendered

    @override
    def delete_cache(self, key: str) -> None:
        self.events.append(f"cache delete {key}")
        self.values.pop(key, None)


class ScriptedCache(UserApiKeyCache):
    def __init__(self, memory: ScriptedMemory) -> None:
        super().__init__(in_memory_cache=memory)
        self.memory = memory


# IdentityStore over the scenario's key rows, with the store's resolve and key_from_principal
class ScriptedIdentity(IdentityStore):
    def __init__(
        self,
        prisma_client: PrismaClient | None,
        cache: ScriptedCache,
        *,
        parent_otel_span: Span | None = None,
        proxy_logging_obj: ProxyLogging | None = None,
    ) -> None:
        del parent_otel_span
        super().__init__(prisma_client, cache, proxy_logging_obj=proxy_logging_obj)
        self.memory = cache.memory

    @override
    async def _resolve_key(self, hashed_token: str) -> UserAPIKeyAuth:
        self.memory.events.append(f"identity resolve {hashed_token}")
        row = self.memory.keys.get(hashed_token)
        if row is None:
            raise ScriptedError("Invalid proxy server token passed")
        fields = MAPPING.validate_python(row)
        fields["token"] = hashed_token
        return KEY.validate_python(fields)


def row_matches(row: MappingRow, where: Mapping[str, JsonValue]) -> bool:
    return (row.get("is_active") is not False) == (where["is_active"] is True) and (
        row["jwt_issuer"] == where["jwt_issuer"]
        and row["jwt_claim_name"] == where["jwt_claim_name"]
        and row["jwt_claim_value"] == where["jwt_claim_value"]
    )


# the Prisma client and its mapping/token tables, with the winner appearing on a conflict
class Client(PrismaClient):
    def __init__(self, scenario: Scenario, events: list[JsonValue]) -> None:
        mappings = scenario.get("mappings")
        self.mappings = [] if mappings is None else mappings
        self.winner = scenario.get("winner")
        write = scenario.get("mapping_write")
        self.write = "ok" if write is None else write
        delete = scenario.get("delete_key")
        self.delete_mode = "ok" if delete is None else delete
        self.events = events

    def __getattr__(self, name: str) -> "Client":
        if name in ("db", "litellm_jwtkeymapping", "litellm_verificationtoken"):
            return self
        raise AttributeError(name)

    async def find_first(self, *, where: Mapping[str, JsonValue]) -> FoundRow | None:
        self.events.append(
            f"mapping find {where['jwt_claim_name']} {where['jwt_claim_value']} "
            f"issuer={where['jwt_issuer']} active={str(where['is_active']).lower()}"
        )
        for row in self.mappings:
            if row_matches(row, where):
                return FoundRow(row["token"])
        return None

    async def create(self, *, data: Mapping[str, JsonValue]) -> None:
        self.events.append(
            f"mapping create issuer={data['jwt_issuer']} claim={data['jwt_claim_name']} "
            f"value={data['jwt_claim_value']} token={data['token']} "
            f"created_by={data['created_by']} updated_by={data['updated_by']}"
        )
        if self.write == "unique":
            if self.winner is not None:
                self.mappings.append(self.winner)
            raise ScriptedError(UNIQUE_CONFLICT)
        if self.write == "fail":
            raise ScriptedError("mapping write refused")

    async def delete(self, *, where: Mapping[str, JsonValue]) -> None:
        self.events.append(f"orphan delete {where['token']}")
        if self.delete_mode == "fail":
            raise ScriptedError("delete refused")


# stands in for generate_key_helper_fn, which _auto_register_jwt_mapping imports at call time
class KeyGenerator:
    def __init__(self, events: list[JsonValue]) -> None:
        self.events = events

    async def __call__(self, **kwargs: JsonValue) -> JsonRow:
        metadata = MAPPING.validate_python(kwargs["metadata"])
        self.events.append(
            f"key create team={kwargs['team_id']} user={kwargs['user_id']} "
            f"org={kwargs['organization_id']} agent={kwargs['agent_id']} "
            "metadata auto_registered=true "
            f"jwt_claim_field={TEXT.validate_python(metadata['jwt_claim_field'])} "
            f"jwt_claim_value={TEXT.validate_python(metadata['jwt_claim_value'])}"
        )
        return {"token": DEFAULT_PLAINTEXT}


def success(key: UserAPIKeyAuth | None, events: list[JsonValue]) -> JsonRow:
    key_row = None if key is None else MAPPING.validate_json(key.model_dump_json())
    fields: JsonValue = None if key_row is None else {name: key_row.get(name) for name in KEY_NAMES}
    return {"events": events, "key": fields}


def failure(error: ProxyException, events: list[JsonValue]) -> JsonRow:
    row: JsonRow = {
        "status": int(error.code),
        "message": error.message,
        "type": error.type,
        "param": "None" if error.param is None else error.param,
        "code": str(error.code),
    }
    return {"error": row, "events": events}


async def answered(scenario: Scenario) -> JsonRow:
    events: list[JsonValue] = []
    if scenario.get("managed_agent") is True:
        detail = "Managed agents require direct JWT authentication without virtual-key mapping"
        denied = _as_proxy_exception(HTTPException(403, detail))
        return failure(denied, events)
    configured = scenario.get("fields")
    auth_fields = JsonRow() if configured is None else configured
    auth = LiteLLM_JWTAuth.model_validate(auth_fields)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L5331
    seeded_cache = scenario.get("cache")
    seeded_keys = scenario.get("identity")
    memory = ScriptedMemory(
        {} if seeded_cache is None else seeded_cache,
        {} if seeded_keys is None else seeded_keys,
        events,
    )
    cache = ScriptedCache(memory)
    client = None if scenario.get("database") is False else Client(scenario, events)
    handler = JWTHandler()
    handler.update_environment(
        prisma_client=client,
        user_api_key_cache=cache,
        litellm_jwtauth=auth,
    )
    logging = ProxyLogging(user_api_key_cache=cache)
    object.__setattr__(user_api_key_auth, "IdentityStore", ScriptedIdentity)
    object.__setattr__(key_management_endpoints, "generate_key_helper_fn", KeyGenerator(events))
    claims = scenario.get("claims")
    try:
        resolved = await _resolve_jwt_to_virtual_key(
            jwt_claims=JsonRow() if claims is None else claims,
            jwt_handler=handler,
            prisma_client=client,
            user_api_key_cache=cache,
            parent_otel_span=None,
            proxy_logging_obj=logging,
        )
        if resolved is None:
            return success(None, events)
        match resolved:
            case UserAPIKeyAuth():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
                return success(resolved, events)
            case _PendingAutoRegister():
                if client is None:
                    raise RuntimeError("a pending registration needs a database")
                given = scenario.get("validated")
                validated: Validated = {} if given is None else given
                registered = await _auto_register_jwt_mapping(
                    virtual_key_claim_field=resolved.claim_field,
                    claim_value=resolved.claim_value,
                    jwt_handler=handler,
                    prisma_client=client,
                    user_api_key_cache=cache,
                    parent_otel_span=None,
                    proxy_logging_obj=logging,
                    cache_key=resolved.cache_key,
                    jwt_issuer=resolved.jwt_issuer,
                    team_id=validated.get("team_id"),
                    user_id=validated.get("user_id"),
                    org_id=validated.get("org_id"),
                    end_user_id=validated.get("end_user_id"),
                    agent_id=validated.get("agent_id"),
                )
                return success(registered, events)
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L106
        return failure(_as_proxy_exception(error), events)


def run(input_value: Scenario) -> JsonValue:
    answer: JsonRow = asyncio.run(answered(input_value))
    return JSON.validate_python(answer)
