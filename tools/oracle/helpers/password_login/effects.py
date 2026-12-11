import logging
from collections.abc import Mapping
from typing import Unpack

from litellm.models.user import LiteLLM_UserTable
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue
from typing_extensions import override

from password_login.types import Effect, EmailWhere, Input, KeyArgs, KeyRequest, Where, Write


class FixtureError(RuntimeError):
    pass


class Effects:
    def __init__(self, value: Input) -> None:
        self.value = value
        self.events: list[Effect] = []
        self.row = None if value["row"] is None else LiteLLM_UserTable.model_validate(value["row"])

    def fail(self, name: str) -> None:
        if self.value["failure"] == name:
            raise FixtureError(name)

    async def find_first(self, *, where: EmailWhere) -> LiteLLM_UserTable | None:
        self.events.append({"effect": "email", "email": where["user_email"]["equals"]})
        self.fail("email")
        return self.row

    async def update(self, *, where: Where, data: Write) -> None:
        if "password" in data:
            self.events.append({"effect": "rehash", "user_id": where["user_id"]})
            self.fail("rehash")
        else:
            breached = data.get("password_reset_required") is True
            self.events.append({
                "effect": "stamp", "user_id": where["user_id"], "breached": breached,
                "at": data["last_breach_check_at"].isoformat(),
            })
            self.fail("stamp")

    async def screen(
        self, _password: str, _settings: Mapping[str, JsonValue], _client: None = None,
    ) -> bool:
        self.events.append({"effect": "screen"})
        return self.value["breached"]

    async def generate(
        self, llm_router: None, request_type: str, **fields: Unpack[KeyArgs],
    ) -> dict[str, str]:
        request: KeyRequest = {
            "llm_router": llm_router, "request_type": request_type,
            "user_id": fields["user_id"], "user_role": fields["user_role"],
            "duration": fields["duration"], "key_max_budget": fields["key_max_budget"],
            "spend": fields["spend"], "team_id": fields["team_id"],
            "models": [], "aliases": {}, "config": {},
            "metadata": fields.get("metadata"), "allowed_routes": fields.get("allowed_routes"),
        }
        self.events.append({"effect": "key", "request": request})
        self.fail("key")
        return {"token": "sk-fixture"}

    def experimental(self, user_info: LiteLLM_UserTable) -> str:
        self.events.append({"effect": "experimental", "user_id": user_info.user_id})
        self.fail("experimental")
        return "litellm_login_fixture"


class Client(PrismaClient):
    def __init__(self, effects: Effects) -> None:
        self.effects = effects
        self.connected = True


class Repository:
    def __init__(self, client: Client) -> None:
        self.table = client.effects
        self.connected = client.connected


class LocalStore:
    def __init__(self, *, blocked: bool) -> None:
        self.values: dict[str, float] = {}
        self.blocked = blocked

    def get_cache(self, key: str) -> float | None:
        if self.blocked:
            return 60.0
        return self.values.get(key)

    def set_cache(self, key: str, value: float, *, ttl: int) -> None:
        del ttl
        self.values[key] = value

    def increment_cache(self, key: str, value: float, *, ttl: int) -> float:
        del ttl
        previous = self.values.get(key)
        total = value if previous is None else previous + value
        self.values[key] = total
        return total

    def delete_cache(self, key: str) -> None:
        if key in self.values:
            del self.values[key]


class Warnings(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.WARNING)
        self.messages: list[str] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        if "Login-time breach screening could not update" in record.getMessage():
            self.messages.append("breach_stamp")
