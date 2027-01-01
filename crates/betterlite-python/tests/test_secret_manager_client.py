import asyncio
import importlib
import inspect
import json
import threading
from collections.abc import Iterator
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Final, Literal, Protocol, Self, TypeAlias

import httpx
import litellm
import pytest
from litellm.integrations.custom_secret_manager import (
    CustomSecretManager as ReferenceCustomManager,
)
from litellm.types.secret_managers.main import KeyManagementSettings as ReferenceSettings
from litellm.types.secret_managers.main import KeyManagementSystem as ReferenceSystem
from messages_server import (
    API_KEY_HEADER,
    GOOD_KEY,
    LITELLM_ASYNC,
    MESSAGES,
    MODEL,
    RESPONSE,
    MessagesServer,
    recorded_header,
    reference_dict,
)
from messages_server import (
    Answer as ReferenceAnswer,
)
from pydantic import BaseModel, JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

import betterlite
from betterlite._integrations.base_secret_manager import RequestTimeout
from betterlite.anthropic_interface.messages import create
from betterlite.integrations.custom_secret_manager import CustomSecretManager
from betterlite.sandbox.sandbox_tools import (
    clear_sandbox_tools,
    register_sandbox_tools,
    resolve_sandbox_tool,
)
from betterlite.skills import get_skill
from betterlite.types.secret_managers.main import KeyManagementSettings, KeyManagementSystem

HOST: Final = "127.0.0.1"
OK: Final = 200
KEY_NAME: Final = "ANTHROPIC_API_KEY"
ANTHROPIC_NAMES: Final = (
    KEY_NAME, "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL",
)
MANAGER_KEY: Final = "sk-manager"
SKILL_ID: Final = "skill_1"
MAX_TOKENS: Final = 64
FIRST: Final = 0
SECOND: Final = 1
SKILL_BODY: Final[dict[str, JsonValue]] = {
    "id": SKILL_ID,
    "created_at": "2025-01-01T00:00:00Z",
    "display_title": "T",
    "latest_version": "v1",
    "source": "custom",
    "type": "skill",
    "updated_at": "2025-01-02T00:00:00Z",
}
TOOL_KEY: Final = "SANDBOX_TOOL_KEY"
FROM_ENV: Final = "sk-from-env"
FROM_MANAGER: Final = "sk-from-manager"
VAULT: Final = "hashicorp_vault"
TOOL_NAME: Final = "env"
TOOLS: Final[list[dict[str, JsonValue]]] = [
    {
        "sandbox_tool_name": TOOL_NAME,
        "litellm_params": {
            "sandbox_provider": "opensandbox",
            "api_key": f"os.environ/{TOOL_KEY}",
            "api_base": "https://os.example",
        },
    },
]

AccessMode: TypeAlias = Literal["read_only", "write_only", "read_and_write"]
CallArgument: TypeAlias = list[dict[str, JsonValue]] | str


class SettingsFields(TypedDict, total=False):
    hosted_keys: list[JsonValue]
    access_mode: AccessMode


class ReferenceCall(Protocol):
    def __call__(self, *args: CallArgument) -> JsonValue: ...


class ReferenceModule(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall: ...


class ResolvedTool(TypedDict):
    api_key: str | None


REFERENCE_TOOLS: ReferenceModule = importlib.import_module("litellm.sandbox.sandbox_tools")
TOOL: Final = TypeAdapter(ResolvedTool)
OUR_SYSTEM: Final = TypeAdapter(KeyManagementSystem | None)
THEIR_SYSTEM: Final = TypeAdapter(ReferenceSystem | None)
OUR_SETTINGS: Final = TypeAdapter(KeyManagementSettings | None)
THEIR_SETTINGS: Final = TypeAdapter(ReferenceSettings | None)
RESOURCE: Final = TypeAdapter(str | None)


class SkillReference(Protocol):
    def __call__(self, *, skill_id: str, api_base: str) -> BaseModel: ...


class ReferenceSkills(Protocol):
    def __getattr__(self, name: str) -> SkillReference: ...


REFERENCE_SKILLS: ReferenceSkills = importlib.import_module("litellm")


# a vault-like client: get_secret calls sync_read_secret(secret_name=...) for hashicorp_vault
@dataclass
class Vault:
    answers: dict[str, str] = field(default_factory=dict[str, str])
    reads: list[str] = field(default_factory=list[str])
    error: str | None = None

    def sync_read_secret(self, secret_name: str) -> str | None:
        self.reads.append(secret_name)
        if self.error is not None:
            raise RuntimeError(self.error)
        return self.answers.get(secret_name)


@dataclass(frozen=True)
class Vaults:
    ours: Vault
    theirs: Vault


class ReadLog:
    def __init__(self) -> None:
        self.reads: list[str] = []
        self.params: list[dict[str, JsonValue] | None] = []

    def record(self, secret_name: str, optional_params: dict[str, JsonValue] | None) -> str:
        self.reads.append(secret_name)
        self.params.append(optional_params)
        return FROM_MANAGER


class OurCustom(CustomSecretManager):
    log: ReadLog

    @override
    async def async_read_secret(
        self,
        secret_name: str,
        optional_params: dict[str, JsonValue] | None = None,
        timeout: RequestTimeout = None,
    ) -> str | None:
        return self.log.record(secret_name, optional_params)

    @override
    def sync_read_secret(
        self,
        secret_name: str,
        optional_params: dict[str, JsonValue] | None = None,
        timeout: RequestTimeout = None,
    ) -> str | None:
        return self.log.record(secret_name, optional_params)


class TheirCustom(ReferenceCustomManager):
    log: ReadLog

    @override
    async def async_read_secret(
        self,
        secret_name: str,
        optional_params: dict[str, JsonValue] | None = None,
        timeout: float | httpx.Timeout | None = None,
    ) -> str | None:
        return self.log.record(secret_name, optional_params)

    @override
    def sync_read_secret(
        self,
        secret_name: str,
        optional_params: dict[str, JsonValue] | None = None,
        timeout: float | httpx.Timeout | None = None,
    ) -> str | None:
        return self.log.record(secret_name, optional_params)


OurClient: TypeAlias = Vault | OurCustom | None
TheirClient: TypeAlias = Vault | TheirCustom | None


@dataclass(frozen=True)
class OurAttributes:
    system: KeyManagementSystem | None
    settings: KeyManagementSettings | None
    resource: str | None


@dataclass(frozen=True)
class TheirAttributes:
    system: ReferenceSystem | None
    settings: ReferenceSettings | None
    resource: str | None


@dataclass(frozen=True)
class VaultCase:
    system: str | None
    settings: SettingsFields | None
    error: str | None
    expected: str
    reads: list[str]


def _install_ours(attributes: OurAttributes) -> None:
    betterlite._key_management_system = attributes.system  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L553
    betterlite._key_management_settings = attributes.settings  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L1309
    betterlite._google_kms_resource_name = attributes.resource  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L552


def _install_theirs(attributes: TheirAttributes) -> None:
    litellm._key_management_system = attributes.system  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L553
    litellm._key_management_settings = attributes.settings  # type: ignore[assignment]  # noqa: SLF001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/secret_managers/main.py#L392
    litellm._google_kms_resource_name = attributes.resource  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L552


# sets the four attributes on betterlite and on litellm, and puts the values it found back
class SecretManagers:
    def __init__(self) -> None:
        our_members: list[tuple[str, JsonValue]] = inspect.getmembers(betterlite)
        their_members: list[tuple[str, JsonValue]] = inspect.getmembers(litellm)
        ours = dict(our_members)
        theirs = dict(their_members)
        self.our_client = betterlite.secret_manager_client
        self.their_client: TheirClient = litellm.secret_manager_client
        self.ours = OurAttributes(
            system=OUR_SYSTEM.validate_python(ours["_key_management_system"]),
            settings=OUR_SETTINGS.validate_python(ours["_key_management_settings"]),
            resource=RESOURCE.validate_python(ours["_google_kms_resource_name"]),
        )
        self.theirs = TheirAttributes(
            system=THEIR_SYSTEM.validate_python(theirs["_key_management_system"]),
            settings=THEIR_SETTINGS.validate_python(theirs["_key_management_settings"]),
            resource=RESOURCE.validate_python(theirs["_google_kms_resource_name"]),
        )

    def install(
        self,
        clients: tuple[OurClient, TheirClient],
        system: str | None,
        settings: SettingsFields | None,
    ) -> None:
        our_settings = None if settings is None else KeyManagementSettings(**settings)
        their_settings = None if settings is None else ReferenceSettings(**settings)
        betterlite.secret_manager_client, litellm.secret_manager_client = clients
        _install_ours(
            OurAttributes(
                system=None if system is None else KeyManagementSystem(system),
                settings=our_settings,
                resource=None,
            ),
        )
        _install_theirs(
            TheirAttributes(
                system=None if system is None else ReferenceSystem(system),
                settings=their_settings,
                resource=None,
            ),
        )

    def restore(self) -> None:
        betterlite.secret_manager_client = self.our_client
        litellm.secret_manager_client = self.their_client
        _install_ours(self.ours)
        _install_theirs(self.theirs)


@pytest.fixture(autouse=False)
def managers(monkeypatch: pytest.MonkeyPatch) -> Iterator[SecretManagers]:
    monkeypatch.setenv(TOOL_KEY, FROM_ENV)
    installed = SecretManagers()
    yield installed
    installed.restore()
    clear_sandbox_tools()
    REFERENCE_TOOLS.clear_sandbox_tools()


def _resolved_keys() -> tuple[str | None, str | None]:
    register_sandbox_tools(TOOLS)
    REFERENCE_TOOLS.register_sandbox_tools(TOOLS)
    ours = TOOL.validate_python(resolve_sandbox_tool(TOOL_NAME))
    theirs = TOOL.validate_python(REFERENCE_TOOLS.resolve_sandbox_tool(TOOL_NAME))
    return ours["api_key"], theirs["api_key"]


@pytest.mark.parametrize(
    "case",
    [
        pytest.param(VaultCase(VAULT, {}, None, FROM_MANAGER, [TOOL_KEY]), id="manager"),
        pytest.param(
            VaultCase(VAULT, {"hosted_keys": [TOOL_KEY]}, None, FROM_MANAGER, [TOOL_KEY]),
            id="hosted",
        ),
        pytest.param(
            VaultCase(VAULT, {"access_mode": "read_and_write"}, None, FROM_MANAGER, [TOOL_KEY]),
            id="read_and_write",
        ),
        pytest.param(
            VaultCase(VAULT, {"hosted_keys": ["OTHER_KEY"]}, None, FROM_ENV, []),
            id="not_hosted",
        ),
        pytest.param(
            VaultCase(VAULT, {"access_mode": "write_only"}, None, FROM_ENV, []),
            id="write_only",
        ),
        pytest.param(VaultCase(VAULT, None, None, FROM_ENV, []), id="no_settings"),
        pytest.param(
            VaultCase(VAULT, {}, f"{TOOL_KEY} is sealed", FROM_ENV, [TOOL_KEY]),
            id="raises",
        ),
        pytest.param(VaultCase(None, {}, None, FROM_ENV, []), id="no_system"),
    ],
)
def test_vault_reads(managers: SecretManagers, case: VaultCase) -> None:
    ours = Vault(answers={TOOL_KEY: FROM_MANAGER}, error=case.error)
    theirs = Vault(answers={TOOL_KEY: FROM_MANAGER}, error=case.error)
    managers.install((ours, theirs), case.system, case.settings)
    assert _resolved_keys() == (case.expected, case.expected)
    assert ours.reads == case.reads
    assert theirs.reads == case.reads


def test_no_client_reads_env(managers: SecretManagers) -> None:
    managers.install((None, None), VAULT, {})
    assert _resolved_keys() == (FROM_ENV, FROM_ENV)


def test_custom_reads(managers: SecretManagers) -> None:
    ours = OurCustom()
    ours.log = ReadLog()
    theirs = TheirCustom()
    theirs.log = ReadLog()
    managers.install((ours, theirs), "custom", {"hosted_keys": [TOOL_KEY]})
    assert _resolved_keys() == (FROM_MANAGER, FROM_MANAGER)
    assert ours.log.reads == [TOOL_KEY]
    assert theirs.log.reads == [TOOL_KEY]
    assert ours.log.params == theirs.log.params


class SkillServer(ThreadingHTTPServer):
    daemon_threads = True
    keys: list[str | None]

    def __init__(self) -> None:
        super().__init__((HOST, 0), _SkillHandler)
        self.keys = []
        _SkillHandler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}"

    @override
    def __enter__(self) -> Self:
        return self

    @override
    def __exit__(
        self,
        _exc_type: type[BaseException] | None,
        _exc_value: BaseException | None,
        _traceback: TracebackType | None,
    ) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()


class _SkillHandler(BaseHTTPRequestHandler):
    owner: ClassVar[SkillServer]

    def do_GET(self) -> None:
        self.owner.keys.append(self.headers.get(API_KEY_HEADER))
        payload = json.dumps(SKILL_BODY).encode()
        self.send_response(OK)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


@pytest.fixture(autouse=False)
def vaults(managers: SecretManagers, monkeypatch: pytest.MonkeyPatch) -> Vaults:
    for name in ANTHROPIC_NAMES:
        monkeypatch.delenv(name, raising=False)
    installed = Vaults(ours=Vault(), theirs=Vault())
    managers.install((installed.ours, installed.theirs), VAULT, {})
    return installed


async def reference_messages(server_url: str) -> ReferenceAnswer:
    call: dict[str, JsonValue] = {
        "model": MODEL, "messages": MESSAGES, "max_tokens": MAX_TOKENS, "api_base": server_url,
    }
    return await LITELLM_ASYNC.acreate(**call)


def test_skill_reads_manager_key(vaults: Vaults) -> None:
    vaults.ours.answers[KEY_NAME] = MANAGER_KEY
    vaults.theirs.answers[KEY_NAME] = MANAGER_KEY
    with SkillServer() as server:
        ours = get_skill(SKILL_ID, api_base=server.url)
        theirs = REFERENCE_SKILLS.get_skill(skill_id=SKILL_ID, api_base=server.url)
        keys = list(server.keys)
    our_dump: dict[str, JsonValue] = ours.model_dump(mode="json")
    their_dump: dict[str, JsonValue] = theirs.model_dump(mode="json")
    assert our_dump == their_dump
    assert keys == [MANAGER_KEY, MANAGER_KEY]
    assert KEY_NAME in vaults.theirs.reads
    assert vaults.ours.reads == [KEY_NAME]


def test_messages_reads_manager_key(vaults: Vaults) -> None:  # ast-grep-ignore: no-long-names
    vaults.ours.answers[KEY_NAME] = GOOD_KEY
    vaults.theirs.answers[KEY_NAME] = GOOD_KEY
    with MessagesServer() as server:
        ours = create(model=MODEL, messages=MESSAGES, max_tokens=MAX_TOKENS, api_base=server.url)
        theirs = reference_dict(asyncio.run(reference_messages(server.url)))
        our_key = recorded_header(server, FIRST, API_KEY_HEADER)
        their_key = recorded_header(server, SECOND, API_KEY_HEADER)
    assert ours == theirs == RESPONSE
    assert our_key == their_key == GOOD_KEY
    assert KEY_NAME in vaults.theirs.reads
    assert KEY_NAME in vaults.ours.reads
