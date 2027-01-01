import asyncio
import importlib
import json
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Final, Protocol, Self

import litellm
import pytest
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
from pydantic import BaseModel, JsonValue
from typing_extensions import override

import betterlite
from betterlite.anthropic_interface.messages import create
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

    def sync_read_secret(self, secret_name: str) -> str | None:
        self.reads.append(secret_name)
        return self.answers.get(secret_name)


@dataclass(frozen=True)
class Vaults:
    ours: Vault
    theirs: Vault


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


# both packages read these module globals per call, and monkeypatch restores them
@pytest.fixture(autouse=False)
def vaults(monkeypatch: pytest.MonkeyPatch) -> Vaults:
    for name in ANTHROPIC_NAMES:
        monkeypatch.delenv(name, raising=False)
    installed = Vaults(ours=Vault(), theirs=Vault())
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(betterlite, "secret_manager_client", installed.ours)
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(betterlite, "_key_management_system", KeyManagementSystem.HASHICORP_VAULT)
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(betterlite, "_key_management_settings", KeyManagementSettings())
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(litellm, "secret_manager_client", installed.theirs)
    # ast-grep-ignore: no-string-mocking
    monkeypatch.setattr(litellm, "_key_management_system", ReferenceSystem.HASHICORP_VAULT)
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
