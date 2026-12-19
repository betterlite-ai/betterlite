import json
from typing import Final

from fastapi import HTTPException
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    MCPServerManager,
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _authorization_is_litellm_admission_credential as admission,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _caller_authorization_fans_out as fanout,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _client_forwarded_authorization_headers as client_headers,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _consumes_caller_authorization as consumes,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _format_byok_openapi_auth_header as format_byok,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _has_explicit_litellm_admission_header as explicit,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _obo_retry_applies as retry,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _passthrough_token_from_mcp_auth_header as passthrough,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _raw_header_value as raw_value,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _resolve_openapi_tool_auth as resolve,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _should_strip_caller_authorization as strip,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _take_forwarded_authorization as take_auth,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _to_server_spec_fail_closed as spec,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1088-L1487
)
from litellm.proxy._types import UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

from b8460.probes import applied, failure
from b8460.wire import SERVER, Input

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def run(value: Input) -> JsonValue:
    server = SERVER.validate_python(value["server"])
    headers = dict(value["headers"])
    auth = None if value["auth"] is None else UserAPIKeyAuth(api_key=value["auth"]["api_key"])
    scope = (
        None if value["scope"] is None
        else [SERVER.validate_python(row) for row in value["scope"]]
    )
    # These pure methods need no caches, credential provider, or discovery clock.
    manager = MCPServerManager.__new__(MCPServerManager)
    try:
        specification: bool | None = spec(server) is not None
    except HTTPException:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/outbound_credentials/adapter.py#L285
        specification = None
    selected_server = server.model_copy()
    selected_server.alias = "selected"
    selected_server.server_name = None
    selected_server.access_groups = []
    chosen = resolve(
        selected_server,
        value["byok"],
        {"selected": value["selected"]} if value["selected"] is not None else None,
        headers,
        auth,
    )
    output = {
        "materialized": applied(value["materialized"]),
        "failure": failure(value["failure_status"]),
        "strip": strip(server, headers, auth),
        "admission": admission(headers, auth),
        "explicit": explicit(headers),
        "raw": raw_value(headers, value["header_name"]),
        "formatted": None if value["byok"] is None else format_byok(server, value["byok"]),
        "client": client_headers(server, value["oauth2"], headers, auth),
        "popped": take_auth(value["oauth2"]),
        "openapi": resolve(server, value["byok"], value["per_server"], headers, auth),
        "selected": (chosen, passthrough(value["selected"])),
        "bearer": manager._extract_bearer_token(value["oauth2"], headers),  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L3847
        "subject": manager._extract_subject_token(value["oauth2"], headers, auth),  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L3868
        "obo": manager._obo_subject_token(server, headers, auth),  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L3885
        "stdio": manager._build_stdio_env(server, headers),  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L3901
        "retry": retry(server, value["subject"]),
        "consumes": consumes(server),
        "fanout": fanout(server, scope),
        "spec": specification,
    }
    return JSON.validate_json(json.dumps(output))
