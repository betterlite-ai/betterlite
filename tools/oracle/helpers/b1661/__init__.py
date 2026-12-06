import json
import os
from typing import Final

from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.encrypt_decrypt_utils import decrypt_value_helper
from pydantic import JsonValue

from .fixtures import (
    BODY,
    GET_PATH,
    PROXY,
    SALT_KEY,
    SALT_KEY_ENV,
    SSO_ENV_VARS,
    UPDATE_PATH,
    Answer,
    App,
    Call,
    ConfigTable,
    FakePrisma,
    Input,
    ProxyConfig,
    SsoTable,
)


def stored_settings(sso: SsoTable) -> JsonValue:
    if sso.row is None:
        return None
    match sso.row.sso_settings:
        case str() as stored:
            value: JsonValue = json.loads(stored)
        case (None | bool() | int() | float() | list() | dict()) as stored:
            value = stored
    result: JsonValue = value
    match value:
        case dict() as entries:
            decrypted: dict[str, JsonValue] = {}
            for key, item in entries.items():
                match item:
                    case str() as stored:
                        decrypted[key] = decrypt_value_helper(
                            value=stored, key=key, return_original_value=True
                        )
                    case (None | bool() | int() | float() | list() | dict()) as kept:
                        decrypted[key] = kept
            result = decrypted
        case (None | bool() | int() | float() | str() | list()) as stored:
            result = stored
    return result


def stored_environment_variables(config: ConfigTable) -> JsonValue:
    if config.row is None:
        return None
    match config.row.param_value:
        case str() as stored:
            result: JsonValue = json.loads(stored)
        case (None | bool() | int() | float() | list() | dict()) as kept:
            result = kept
    return result


def environment_after() -> dict[str, str]:
    return {name: os.environ[name] for name in SSO_ENV_VARS if name in os.environ}


CALLER: Final = UserAPIKeyAuth(user_id="b1661-oracle", user_role=LitellmUserRoles.INTERNAL_USER)


def answer_for(call: Call) -> Answer:
    saved = {name: os.environ.get(name) for name in SSO_ENV_VARS}
    try:
        for name in SSO_ENV_VARS:
            os.environ.pop(name, None)
        environment = call.get("environment")
        if environment is not None:
            for name, value in environment.items():
                os.environ[name] = value
        sso = SsoTable(call.get("sso_settings"))
        config = ConfigTable(call.get("environment_variables"))
        connected = call.get("database")
        if connected is None:
            connected = False
        PROXY.prisma_client = FakePrisma(sso, config) if connected else None
        store_model_in_db = call.get("store_model_in_db")
        if store_model_in_db is None:
            store_model_in_db = False
        PROXY.store_model_in_db = store_model_in_db
        PROXY.proxy_config = ProxyConfig(call.get("reload_error"))
        client = TestClient(App(CALLER), raise_server_exceptions=False)
        if call["request"] == "get":
            response = client.get(GET_PATH)
        else:
            response = client.patch(UPDATE_PATH, json=call.get("body"))
        return {
            "status": response.status_code,
            "body": BODY.validate_json(response.content),
            "sso_settings": stored_settings(sso) if connected else None,
            "environment_variables": stored_environment_variables(config) if connected else None,
            "environment": environment_after(),
        }
    finally:
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value


def run(input_value: Input) -> list[Answer]:
    saved_salt = os.environ.get(SALT_KEY_ENV)
    os.environ[SALT_KEY_ENV] = SALT_KEY
    try:
        return [answer_for(call) for call in input_value["calls"]]
    finally:
        if saved_salt is None:
            os.environ.pop(SALT_KEY_ENV, None)
        else:
            os.environ[SALT_KEY_ENV] = saved_salt
