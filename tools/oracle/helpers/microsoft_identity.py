from typing import Final, Protocol, TypedDict, runtime_checkable
from unittest.mock import patch

from litellm.proxy.management_endpoints import ui_sso
from litellm.proxy.management_endpoints.types import CustomOpenID
from litellm.proxy.management_endpoints.ui_sso import MicrosoftSSOHandler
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


@runtime_checkable
class Converter(Protocol):
    def openid_from_response(
        self,
        response: dict[str, JsonValue],
        team_ids: list[str],
        user_role: str | None,
    ) -> CustomOpenID: ...


CONVERTER: Final = TypeAdapter[Converter](
    Converter, config=ConfigDict(arbitrary_types_allowed=True)
)
IDENTITY: Final = TypeAdapter(Identity)


def run(input_value: Input) -> Output:
    fields = input_value["attributes"]
    roles = MicrosoftSSOHandler.get_app_roles_from_id_token(input_value["id_token"])
    role = MicrosoftSSOHandler.get_user_role_from_app_roles(roles)
    converter = CONVERTER.validate_python(MicrosoftSSOHandler())
    with (
        patch.object(ui_sso, "MICROSOFT_USER_EMAIL_ATTRIBUTE", fields["email"]),
        patch.object(ui_sso, "MICROSOFT_USER_DISPLAY_NAME_ATTRIBUTE", fields["display_name"]),
        patch.object(ui_sso, "MICROSOFT_USER_ID_ATTRIBUTE", fields["user_id"]),
        patch.object(ui_sso, "MICROSOFT_USER_FIRST_NAME_ATTRIBUTE", fields["first_name"]),
        patch.object(ui_sso, "MICROSOFT_USER_LAST_NAME_ATTRIBUTE", fields["last_name"]),
    ):
        identity = converter.openid_from_response(
            input_value["userinfo"], input_value["team_ids"], role
        )
    return {"app_roles": roles, "identity": IDENTITY.validate_json(identity.model_dump_json())}
