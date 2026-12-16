import asyncio
import os
import sys
from collections.abc import Awaitable
from types import ModuleType
from typing import Final, Never, Protocol, TypedDict, runtime_checkable

from litellm.proxy._types import SSOUserDefinedValues
from litellm.proxy.management_endpoints import ui_sso
from litellm.proxy.management_endpoints.types import CustomOpenID
from pydantic import BaseModel, ConfigDict, TypeAdapter
from starlette.exceptions import HTTPException
from starlette.requests import Request
from starlette.responses import Response


class Identity(TypedDict):
    id: str | None
    email: str | None
    first_name: str | None
    last_name: str | None
    team_ids: list[str]


class General(TypedDict):
    ui_access_mode: dict[str, str] | str | None


class Input(TypedDict):
    mapping: bool
    identity: Identity
    general_settings: General
    environment: dict[str, str]


class Projection(TypedDict):
    user_email: str | None
    user_id: str | None
    user_role: str | None


class Denial(BaseModel):
    code: int


class CapturedError(Exception):
    def __init__(self, values: Projection) -> None:
        super().__init__("reached user reconciliation")
        self.values = values


OPENID: Final[TypeAdapter[CustomOpenID]] = TypeAdapter(CustomOpenID)


class Provider:
    def __init__(self, data: Input) -> None:
        self.data = data

    async def read_acs_post_data(self, request: Request) -> dict[str, str]:
        if request.method != "POST":
            raise ValueError("SAML callback requires a POST")
        return {"SAMLResponse": "fixture"}

    async def handle_acs(
        self, **_inputs: Request | dict[str, str] | None
    ) -> Identity | CustomOpenID:
        identity = self.data["identity"]
        if self.data["mapping"]:
            return identity
        return OPENID.validate_python(identity)


class Server(ModuleType):
    general_settings: General
    prisma_client = True
    premium_user = True
    master_key = "fixture"
    user_api_key_cache = None
    user_custom_sso = None
    proxy_logging_obj = None
    redis_usage_cache = None
    jwt_handler = None
    generate_key_helper_fn = None


class Lookup(Protocol):
    def __call__(
        self,
        *,
        user_defined_values: SSOUserDefinedValues,
        **fields: None | str | bool | Identity | CustomOpenID,
    ) -> Awaitable[Never]: ...


@runtime_checkable
class Endpoints(Protocol):
    SAMLAuthHandler: Provider
    ProxyException: type[Exception]
    get_user_info_from_db: Lookup

    async def saml_callback(self, request: Request) -> Response: ...


ENDPOINTS: Final = TypeAdapter[Endpoints](
    Endpoints, config=ConfigDict(arbitrary_types_allowed=True)
)


async def capture(
    *,
    user_defined_values: SSOUserDefinedValues,
    **_rest: None | str | bool | Identity | CustomOpenID,
) -> Never:
    values = Projection(
        user_email=user_defined_values["user_email"],
        user_id=user_defined_values["user_id"],
        user_role=user_defined_values["user_role"],
    )
    raise CapturedError(values)


def run(input_value: Input) -> Projection | int:
    # Each helper runs in a fresh process. Stop the browser callback before its first DB operation.
    os.environ.update(input_value["environment"])
    server = Server("litellm.proxy.proxy_server")
    server.general_settings = input_value["general_settings"]
    sys.modules[server.__name__] = server
    endpoints = ENDPOINTS.validate_python(ui_sso)
    endpoints.SAMLAuthHandler = Provider(input_value)
    endpoints.get_user_info_from_db = capture
    scope = {"type": "http", "method": "POST"}
    try:
        asyncio.run(endpoints.saml_callback(Request(scope)))
    except CapturedError as captured:
        return captured.values
    except HTTPException as error:
        return error.status_code
    except endpoints.ProxyException as error:
        return Denial.model_validate(error, from_attributes=True).code
    raise RuntimeError("callback did not reach reconciliation")
