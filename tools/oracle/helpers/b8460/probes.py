import asyncio
from collections.abc import Generator

import httpx2
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _extract_upstream_auth_failure as challenge,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1457
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _materialize_auth_headers as materialize,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1357
)
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    _upstream_failure_suffix as suffix,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L1470
)
from typing_extensions import override

from b8460.wire import Materialized


class HeaderAuth(httpx2.Auth):
    def __init__(self, value: Materialized) -> None:
        self.header_name = value["name"]
        self.value = value["value"]

    @override
    def auth_flow(
        self, request: httpx2.Request
    ) -> Generator[httpx2.Request, httpx2.Response, None]:
        if self.header_name is not None and self.value is not None and self.header_name:
            request.headers[self.header_name] = self.value
        yield request


def applied(value: Materialized | None) -> dict[str, str] | None:
    auth = None if value is None else HeaderAuth(value)
    return asyncio.run(materialize(auth))


def failure(status: int | None) -> tuple[tuple[int, str | None] | None, str]:
    error: Exception = RuntimeError("no upstream response")
    if status is not None:
        error = httpx2.HTTPStatusError(
            "upstream failed",
            request=httpx2.Request("GET", "https://example.test/"),
            response=httpx2.Response(status),
        )
    return challenge(error), suffix(error)
