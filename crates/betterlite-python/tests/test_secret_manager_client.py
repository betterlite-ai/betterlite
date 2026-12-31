import importlib
import inspect
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Final, Literal, Protocol, TypeAlias

import httpx
import litellm
import pytest
from litellm.integrations.custom_secret_manager import (
    CustomSecretManager as ReferenceCustomManager,
)
from litellm.types.secret_managers.main import KeyManagementSettings as ReferenceSettings
from litellm.types.secret_managers.main import KeyManagementSystem as ReferenceSystem
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

import betterlite
from betterlite._integrations.base_secret_manager import RequestTimeout
from betterlite.integrations.custom_secret_manager import CustomSecretManager
from betterlite.sandbox.sandbox_tools import (
    clear_sandbox_tools,
    register_sandbox_tools,
    resolve_sandbox_tool,
)
from betterlite.types.secret_managers.main import KeyManagementSettings, KeyManagementSystem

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


class Vault:
    def __init__(self, error: str | None) -> None:
        self.error = error
        self.reads: list[str] = []

    def sync_read_secret(self, secret_name: str) -> str | None:
        self.reads.append(secret_name)
        if self.error is not None:
            raise RuntimeError(self.error)
        return FROM_MANAGER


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
    client: OurClient
    system: KeyManagementSystem | None
    settings: KeyManagementSettings | None
    resource: str | None


@dataclass(frozen=True)
class TheirAttributes:
    client: TheirClient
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
    betterlite.secret_manager_client = attributes.client
    betterlite._key_management_system = attributes.system  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L553
    betterlite._key_management_settings = attributes.settings  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L1309
    betterlite._google_kms_resource_name = attributes.resource  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L552


def _install_theirs(attributes: TheirAttributes) -> None:
    litellm.secret_manager_client = attributes.client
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
        self.ours = OurAttributes(
            client=None,
            system=OUR_SYSTEM.validate_python(ours["_key_management_system"]),
            settings=OUR_SETTINGS.validate_python(ours["_key_management_settings"]),
            resource=RESOURCE.validate_python(ours["_google_kms_resource_name"]),
        )
        self.theirs = TheirAttributes(
            client=None,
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
        _install_ours(
            OurAttributes(
                client=clients[0],
                system=None if system is None else KeyManagementSystem(system),
                settings=our_settings,
                resource=None,
            ),
        )
        _install_theirs(
            TheirAttributes(
                client=clients[1],
                system=None if system is None else ReferenceSystem(system),
                settings=their_settings,
                resource=None,
            ),
        )

    def restore(self) -> None:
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
    ours = Vault(case.error)
    theirs = Vault(case.error)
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
