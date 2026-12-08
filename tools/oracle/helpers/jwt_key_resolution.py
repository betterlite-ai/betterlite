import asyncio
from collections.abc import Mapping
from typing import Final, Literal, NotRequired, TypedDict

from fastapi import HTTPException
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.proxy._types import LiteLLM_JWTAuth, ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import user_api_key_auth
from litellm.proxy.auth.auth_exception_handler import (
    _as_proxy_exception,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L79
)
from litellm.proxy.auth.handle_jwt import JWTHandler
from litellm.proxy.auth.resolvers.exceptions import KeyNotFoundError
from litellm.proxy.auth.resolvers.store import IdentityStore
from litellm.proxy.auth.user_api_key_auth import (
    _auto_register_jwt_mapping,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L942-L1081
    _resolve_jwt_to_virtual_key,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L1121-L1307
)
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints import key_management_endpoints
from litellm.proxy.utils import PrismaClient, ProxyLogging
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter
from typing_extensions import override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
MAPPING: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
JsonRow = dict[str, JsonValue]
Behavior = Literal["fallback_team_mapping", "reject", "auto_register"]
Write = Literal["ok", "unique", "fail"]
Delete = Literal["ok", "fail"]
MANAGED_AGENT_STATUS: Final = 403
MANAGED_AGENT_DETAIL: Final = "Managed agents require direct JWT authentication without virtual-key mapping"
UNIQUE_CONFLICT: Final = (
    "Unique constraint failed on the fields: (`jwt_issuer`,`jwt_claim_name`,`jwt_claim_value`)"
)
DEFAULT_PLAINTEXT: Final = "sk-auto-registered"


class MappingRow(TypedDict, total=False):
    jwt_issuer: str
    jwt_claim_name: str
    jwt_claim_value: str
    token: str
    is_active: bool | None


# the key row IdentityStore.resolve reads; an absent token is the map's hash
class KeyRow(TypedDict, total=False):
    token: str
    user_id: str
    team_id: str
    org_id: str
    end_user_id: str


# the identity JWTAuthManager.auth_builder validated before auto-registration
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
    plaintext: NotRequired[str]
    mapping_write: NotRequired[Write]
    delete_key: NotRequired[Delete]


class Input(TypedDict):
    scenarios: list[Scenario]


class UniqueConflictError(Exception): ...


class MappingWriteRefusedError(Exception): ...


class OrphanDeleteRefusedError(Exception): ...


# a mapping row as LiteLLM's own pydantic models read it; extra table columns are allowed
class Row(BaseModel):
    model_config = ConfigDict(extra="allow")


# the cache the scenario seeds; every read and write is an event, as on the Rust side
class ScriptedMemory(InMemoryCache):
    def __init__(self, values: dict[str, str], keys: dict[str, KeyRow], events: list[str]) -> None:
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
        ttl = number_text(kwargs.get("ttl"))
        self.events.append(f"cache set {key} {rendered} ttl {ttl}")
        self.values[key] = rendered

    @override
    def delete_cache(self, key: str) -> None:
        self.events.append(f"cache delete {key}")
        self.values.pop(key, None)


class ScriptedCache(UserApiKeyCache):
    def __init__(self, memory: ScriptedMemory) -> None:
        super().__init__(in_memory_cache=memory)
        self.memory = memory


# IdentityStore over the scenario's key rows, with the same resolve and key_from_principal the production store uses
class ScriptedIdentity(IdentityStore):
    memory: ScriptedMemory

    def __init__(
        self,
        prisma_client: PrismaClient | None,
        cache: ScriptedCache,
        *,
        parent_otel_span: object = None,
        proxy_logging_obj: ProxyLogging | None = None,
    ) -> None:
        del parent_otel_span
        super().__init__(prisma_client, cache, parent_otel_span=None, proxy_logging_obj=proxy_logging_obj)
        self.memory = cache.memory

    @override
    async def _resolve_key(self, hashed_token: str) -> UserAPIKeyAuth:
        self.memory.events.append(f"identity resolve {hashed_token}")
        row = self.memory.keys.get(hashed_token)
        if row is None:
            raise KeyNotFoundError(hashed_token)
        return identity_key(row, hashed_token)


# the mapping table get_jwt_key_mapping_object reads, with the concurrent winner appearing on a unique conflict
class MappingTable:
    def __init__(
        self,
        mappings: list[MappingRow],
        winner: MappingRow | None,
        write: Write,
        events: list[str],
    ) -> None:
        self.mappings = mappings
        self.winner = winner
        self.write = write
        self.events = events

    async def find_first(self, *, where: Mapping[str, JsonValue]) -> Row | None:
        name = TEXT.validate_python(where.get("jwt_claim_name"))
        value = TEXT.validate_python(where.get("jwt_claim_value"))
        issuer = TEXT.validate_python(where.get("jwt_issuer"))
        active = where.get("is_active") is True
        rendered = boolean_text(where.get("is_active"))
        self.events.append(f"mapping find {name} {value} issuer={issuer} active={rendered}")
        for row in self.mappings:
            if mapping_matches(row, name, value, issuer, active=active):
                return Row.model_validate(row)
        return None

    async def create(self, *, data: Mapping[str, JsonValue]) -> None:
        issuer = TEXT.validate_python(data.get("jwt_issuer"))
        claim = TEXT.validate_python(data.get("jwt_claim_name"))
        value = TEXT.validate_python(data.get("jwt_claim_value"))
        token = TEXT.validate_python(data.get("token"))
        created_by = TEXT.validate_python(data.get("created_by"))
        updated_by = TEXT.validate_python(data.get("updated_by"))
        self.events.append(
            f"mapping create issuer={issuer} claim={claim} value={value} "
            f"token={token} created_by={created_by} updated_by={updated_by}"
        )
        if self.write == "unique":
            if self.winner is not None:
                self.mappings.append(self.winner)
            raise UniqueConflictError(UNIQUE_CONFLICT)
        if self.write == "fail":
            raise MappingWriteRefusedError("mapping write refused")


# the verification token table the race cleanup deletes its orphan from
class TokenTable:
    def __init__(self, delete: Delete, events: list[str]) -> None:
        self.delete = delete
        self.events = events

    async def delete(self, *, where: Mapping[str, JsonValue]) -> None:
        token = TEXT.validate_python(where.get("token"))
        self.events.append(f"orphan delete {token}")
        if self.delete == "fail":
            raise OrphanDeleteRefusedError("delete refused")


class Db(PrismaWrapper):
    def __init__(self, mappings: MappingTable, tokens: TokenTable) -> None:
        self.mappings = mappings
        self.tokens = tokens

    @override
    def __getattr__(self, name: str) -> MappingTable | TokenTable:
        if name == "litellm_jwtkeymapping":
            return self.mappings
        if name == "litellm_verificationtoken":
            return self.tokens
        raise AttributeError(name)


class Client(PrismaClient):
    def __init__(self, mappings: MappingTable, tokens: TokenTable) -> None:
        self.db = Db(mappings, tokens)


# stands in for generate_key_helper_fn, which _auto_register_jwt_mapping imports at call time
class KeyGenerator:
    def __init__(self, plaintext: str, events: list[str]) -> None:
        self.plaintext = plaintext
        self.events = events

    async def __call__(self, **kwargs: JsonValue) -> JsonRow:
        metadata = kwargs.get("metadata")
        fields: Mapping[str, JsonValue] = {} if metadata is None else MAPPING.validate_python(metadata)
        claim_field = TEXT.validate_python(fields.get("jwt_claim_field"))
        claim_value = TEXT.validate_python(fields.get("jwt_claim_value"))
        self.events.append(
            f"key create team={optional_text(kwargs.get('team_id'))} "
            f"user={optional_text(kwargs.get('user_id'))} "
            f"org={optional_text(kwargs.get('organization_id'))} "
            f"agent={optional_text(kwargs.get('agent_id'))} "
            "metadata auto_registered=true "
            f"jwt_claim_field={claim_field} jwt_claim_value={claim_value}"
        )
        row: JsonRow = {"token": self.plaintext}
        return row


def fields_of(scenario: Scenario) -> JsonRow:
    given = scenario.get("fields")
    return {} if given is None else given


def claims_of(scenario: Scenario) -> JsonRow:
    given = scenario.get("claims")
    return {} if given is None else given


def mappings_of(scenario: Scenario) -> list[MappingRow]:
    given = scenario.get("mappings")
    return [] if given is None else given


def cache_of(scenario: Scenario) -> dict[str, str]:
    given = scenario.get("cache")
    return {} if given is None else given


def identity_of(scenario: Scenario) -> dict[str, KeyRow]:
    given = scenario.get("identity")
    return {} if given is None else given


def validated_of(scenario: Scenario) -> Validated:
    given = scenario.get("validated")
    return {} if given is None else given


def client_of(scenario: Scenario, events: list[str]) -> Client | None:
    if scenario.get("database") is False:
        return None
    write = scenario.get("mapping_write")
    delete = scenario.get("delete_key")
    mappings = MappingTable(
        mappings_of(scenario),
        scenario.get("winner"),
        "ok" if write is None else write,
        events,
    )
    tokens = TokenTable("ok" if delete is None else delete, events)
    return Client(mappings, tokens)


def identity_key(row: KeyRow, hashed_token: str) -> UserAPIKeyAuth:
    token = row.get("token")
    fields: JsonRow = {"token": hashed_token if token is None else token}
    for name, value in (
        ("user_id", row.get("user_id")),
        ("team_id", row.get("team_id")),
        ("org_id", row.get("org_id")),
        ("end_user_id", row.get("end_user_id")),
    ):
        if value is not None:
            fields[name] = value
    return UserAPIKeyAuth.model_validate(fields)


def active_of(row: MappingRow) -> bool:
    return row.get("is_active") is not False


def mapping_matches(
    row: MappingRow, name: str, value: str, issuer: str, *, active: bool
) -> bool:
    return (
        active_of(row) == active
        and TEXT.validate_python(row.get("jwt_issuer", "")) == issuer
        and TEXT.validate_python(row.get("jwt_claim_name", "")) == name
        and TEXT.validate_python(row.get("jwt_claim_value", "")) == value
    )


def boolean_text(value: JsonValue) -> str:
    return "true" if value is True else "false"


def optional_text(value: JsonValue) -> str:
    return "none" if value is None else TEXT.validate_python(value)


# Rust's f64 Display drops a whole number's fractional part, and its bool Display is lowercase
def number_text(value: JsonValue) -> str:
    if isinstance(value, float) and value.is_integer():
        return str(int(value))
    return str(value)


def key_fields(key: UserAPIKeyAuth) -> JsonValue:
    rendered = JSON.validate_json(key.model_dump_json())
    row: JsonRow = {}
    for name in ("token", "user_id", "team_id", "org_id", "end_user_id", "api_key"):
        row[name] = rendered.get(name) if isinstance(rendered, dict) else None
    return JSON.validate_python(row)


def success(key: UserAPIKeyAuth | None, events: list[str]) -> JsonValue:
    row: JsonRow = {
        "events": JSON.validate_python(events),
        "key": None if key is None else key_fields(key),
    }
    return JSON.validate_python(row)


def failure(error: ProxyException, events: list[str]) -> JsonValue:
    row: JsonRow = {
        "status": int(error.code),
        "message": error.message,
        "type": error.type,
        "param": "None" if error.param is None else error.param,
        "code": str(error.code),
    }
    payload: JsonRow = {"error": JSON.validate_python(row), "events": JSON.validate_python(events)}
    return JSON.validate_python(payload)


async def answered(scenario: Scenario) -> JsonValue:
    events: list[str] = []
    if scenario.get("managed_agent") is True:
        denied = _as_proxy_exception(HTTPException(MANAGED_AGENT_STATUS, MANAGED_AGENT_DETAIL))
        return failure(denied, events)
    memory = ScriptedMemory(cache_of(scenario), identity_of(scenario), events)
    cache = ScriptedCache(memory)
    client = client_of(scenario, events)
    handler = JWTHandler()
    handler.update_environment(
        prisma_client=client,
        user_api_key_cache=cache,
        litellm_jwtauth=LiteLLM_JWTAuth(**fields_of(scenario)),
    )
    logging = ProxyLogging(user_api_key_cache=cache)
    plaintext = scenario.get("plaintext")
    generator = KeyGenerator(DEFAULT_PLAINTEXT if plaintext is None else plaintext, events)
    object.__setattr__(user_api_key_auth, "IdentityStore", ScriptedIdentity)
    object.__setattr__(key_management_endpoints, "generate_key_helper_fn", generator)
    try:
        resolved = await _resolve_jwt_to_virtual_key(
            jwt_claims=claims_of(scenario),
            jwt_handler=handler,
            prisma_client=client,
            user_api_key_cache=cache,
            parent_otel_span=None,
            proxy_logging_obj=logging,
        )
        if isinstance(resolved, UserAPIKeyAuth) or resolved is None:
            return success(resolved, events)
        if client is None:
            raise RuntimeError("a pending registration needs a database")
        validated = validated_of(scenario)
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
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L106
        return failure(_as_proxy_exception(error), events)
    return success(registered, events)


async def answered_all(input_value: Input) -> JsonRow:
    answers = [await answered(scenario) for scenario in input_value["scenarios"]]
    return {"scenarios": answers}


def run(input_value: Input) -> JsonValue:
    return JSON.validate_python(asyncio.run(answered_all(input_value)))
