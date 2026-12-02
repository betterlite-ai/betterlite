from fastapi import FastAPI, Request, Response
from fastapi.responses import JSONResponse
from litellm.proxy._types import ProxyException
from litellm.proxy.response_api_endpoints import endpoints


# the proxy's exception envelope, which lives on the proxy_server app these routes are mounted on
async def proxy_failure(request: Request, exc: Exception) -> Response:
    del request
    match exc:
        case ProxyException():
            return JSONResponse(
                status_code=int(exc.code) if exc.code else 500,
                content={
                    "error": {
                        "message": exc.message,
                        "type": exc.type,
                        "param": exc.param,
                        "code": exc.code,
                    }
                },
                headers=exc.headers,
            )
    return JSONResponse(status_code=500, content={"error": {"message": "unhandled exception"}})


# the responses routes over the fake proxy_server, with its own auth and token counter
class App(FastAPI):
    def __init__(self) -> None:
        super().__init__()
        self.include_router(endpoints.router)
        self.add_exception_handler(ProxyException, proxy_failure)
