from typing import Final, Literal, Required, TypeAlias, TypedDict

from pydantic import JsonValue, TypeAdapter

JsonObject: TypeAlias = dict[str, JsonValue]
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
SALT_KEY_ENV: Final = "LITELLM_SALT_KEY"
SALT_KEY: Final = "b1648-oracle-key"
PATH: Final = "/config_overrides/cyberark"
PROBE_PATH: Final = "/config_overrides/cyberark/test_connection"
FIELDS: Final[tuple[tuple[str, str], ...]] = (
    ("cyberark_api_base", "CYBERARK_API_BASE"),
    ("cyberark_account", "CYBERARK_ACCOUNT"),
    ("cyberark_username", "CYBERARK_USERNAME"),
    ("cyberark_api_key", "CYBERARK_API_KEY"),
    ("client_cert", "CYBERARK_CLIENT_CERT"),
    ("client_key", "CYBERARK_CLIENT_KEY"),
    ("ssl_verify", "CYBERARK_SSL_VERIFY"),
    ("refresh_interval", "CYBERARK_REFRESH_INTERVAL"),
)
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class StoredInput(TypedDict):
    config_value: JsonValue


class Step(TypedDict, total=False):
    method: Required[Literal["GET", "POST", "DELETE"]]
    probe: bool
    body: str
    role: Literal["admin", "viewer", "member"]
    auth_status: int
    whoami_status: int


class Input(TypedDict, total=False):
    steps: Required[list[Step]]
    environment: dict[str, str]
    stored: StoredInput
    manager: Literal["cyberark", "hashicorp_vault"]
    database: bool
    auth_status: int
    whoami_status: int


class Response(TypedDict):
    status: int
    body: JsonValue


class Certificate(TypedDict):
    certificate: str
    key: str


class Upstream(TypedDict):
    method: str
    url: str
    authorization: str | None
    verify_tls: bool
    certificate: Certificate | None


class Answer(TypedDict):
    responses: list[Response]
    environment: dict[str, str | None]
    stored: JsonObject | None
    upstream: list[Upstream]
