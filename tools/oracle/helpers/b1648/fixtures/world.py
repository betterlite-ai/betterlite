from __future__ import annotations

import os
from contextlib import ExitStack
from types import TracebackType
from typing import Self

import litellm
from fastapi.testclient import TestClient
from litellm.secret_managers import cyberark_secret_manager as cyberark
from pydantic import JsonValue

from .proxy import (
    PROXY,
    App,
    AuthCaller,
    FakePrisma,
    Table,
    auth_for,
    decrypt_config,
    patched,
    seed_row,
)
from .records import (
    BODY,
    FIELDS,
    PATH,
    PROBE_PATH,
    Answer,
    Input,
    JsonObject,
    Response,
    Step,
)
from .transport import HashicorpVaultClient, Transport


class World:
    def __init__(self, input_value: Input) -> None:
        self.input = input_value
        self.transport = Transport()
        self.stack = ExitStack()
        self.table = Table(None)
        self.caller = AuthCaller()
        self.client: TestClient

    def __enter__(self) -> Self:
        self.stack.enter_context(patched(self.transport))
        environment = self.input.get("environment")
        if environment is not None:
            for name, value in environment.items():
                os.environ[name] = value
        auth_status = self.input.get("auth_status")
        self.transport.auth_status = 200 if auth_status is None else auth_status
        whoami_status = self.input.get("whoami_status")
        self.transport.whoami_status = 200 if whoami_status is None else whoami_status
        self.table = Table(seed_row(self.input.get("stored")))
        database = self.input.get("database")
        PROXY.prisma_client = None if database is False else FakePrisma(self.table)
        manager = self.input.get("manager")
        if manager == "cyberark":
            cyberark.CyberArkSecretManager()
        elif manager == "hashicorp_vault":
            litellm.secret_manager_client = HashicorpVaultClient()
        self.client = TestClient(App(self.caller), raise_server_exceptions=False)
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        self.stack.close()

    def step(self, entry: Step) -> Response:
        auth_status = entry.get("auth_status")
        if auth_status is not None:
            self.transport.auth_status = auth_status
        whoami_status = entry.get("whoami_status")
        if whoami_status is not None:
            self.transport.whoami_status = whoami_status
        self.caller.caller = auth_for(entry.get("role"))
        method = entry["method"]
        path = PROBE_PATH if entry.get("probe") is True else PATH
        body = entry.get("body")
        if body is None:
            response = self.client.request(method, path)
        else:
            response = self.client.request(
                method, path, content=body, headers={"content-type": "application/json"}
            )
        return Response(status=response.status_code, body=BODY.validate_json(response.content))

    def finish(self, responses: list[Response]) -> Answer:
        return Answer(
            responses=responses,
            environment=self.environment(),
            stored=self.stored(),
            upstream=self.transport.requests,
        )

    def environment(self) -> dict[str, str | None]:
        return {field: os.environ.get(env_var) for field, env_var in FIELDS}

    def stored(self) -> JsonObject | None:
        row = self.table.row
        if row is None:
            return None
        return decrypted_stored(decoded_stored(row.config_value))


def decoded_stored(value: JsonValue) -> JsonValue:
    match value:
        case str() as text:
            return BODY.validate_json(text)
        case bool() | int() | float() | None | dict() | list():
            return value


def decrypted_stored(value: JsonValue) -> JsonObject | None:
    match value:
        case dict() as entries:
            return decrypt_config(entries)
        case bool() | int() | float() | None | str() | list():
            return None
