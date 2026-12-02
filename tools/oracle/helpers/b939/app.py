from fastapi import FastAPI
from litellm.proxy.response_api_endpoints import endpoints


# the responses routes over the fake proxy_server, with the endpoint's own key check and counter dependency
class App(FastAPI):
    def __init__(self) -> None:
        super().__init__()
        self.include_router(endpoints.router)
