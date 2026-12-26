import os
from collections.abc import Callable, Sequence
from importlib import import_module
from typing import Final, Protocol, TypedDict, runtime_checkable

from pydantic import ConfigDict, JsonValue, TypeAdapter


class Attributes(TypedDict):
    email: str
    display_name: str
    user_id: str
    first_name: str
    last_name: str


class Input(TypedDict):
    attributes: Attributes
    userinfo: dict[str, JsonValue]
    team_ids: list[str]
    id_token: str | None


class Identity(TypedDict):
    id: str | None
    email: str | None
    first_name: str | None
    last_name: str | None
    display_name: str | None
    picture: str | None
    provider: str | None
    team_ids: list[str]
    user_role: str | None
    extra_fields: dict[str, JsonValue] | None


class Output(TypedDict):
    app_roles: list[str]
    identity: Identity


class IdentityModel(Protocol):
    def model_dump_json(self) -> str: ...


class Converter(Protocol):
    def get_app_roles_from_id_token(self, id_token: str | None) -> list[str]: ...
    def get_user_role_from_app_roles(self, app_roles: Sequence[str] | None) -> str | None: ...
    def openid_from_response(
        self,
        response: dict[str, JsonValue],
        team_ids: list[str],
        user_role: str | None,
    ) -> IdentityModel: ...


@runtime_checkable
class SsoModule(Protocol):
    MicrosoftSSOHandler: Callable[[], Converter]


MODULE: Final = TypeAdapter[SsoModule](SsoModule, config=ConfigDict(arbitrary_types_allowed=True))
IDENTITY: Final = TypeAdapter(Identity)


def run(input_value: Input) -> Output:
    fields = input_value["attributes"]
    # dispatch.py starts a fresh process per call; LiteLLM reads these constants at import time.
    os.environ.update(
        {
            "MICROSOFT_USER_EMAIL_ATTRIBUTE": fields["email"],
            "MICROSOFT_USER_DISPLAY_NAME_ATTRIBUTE": fields["display_name"],
            "MICROSOFT_USER_ID_ATTRIBUTE": fields["user_id"],
            "MICROSOFT_USER_FIRST_NAME_ATTRIBUTE": fields["first_name"],
            "MICROSOFT_USER_LAST_NAME_ATTRIBUTE": fields["last_name"],
        }
    )
    module = MODULE.validate_python(import_module("litellm.proxy.management_endpoints.ui_sso"))
    converter = module.MicrosoftSSOHandler()
    roles = converter.get_app_roles_from_id_token(input_value["id_token"])
    role = converter.get_user_role_from_app_roles(roles)
    identity = converter.openid_from_response(
        input_value["userinfo"], input_value["team_ids"], role
    )
    return {"app_roles": roles, "identity": IDENTITY.validate_json(identity.model_dump_json())}
