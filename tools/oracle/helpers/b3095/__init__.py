import asyncio

from litellm.proxy.management_endpoints.daily_activity_scopes import (
    AGENT_RESOLVER,
    CUSTOMER_RESOLVER,
    ORGANIZATION_RESOLVER,
    TAG_RESOLVER,
    TEAM_RESOLVER,
    USER_RESOLVER,
)
from pydantic import JsonValue

from .resolution import dispatch_value
from .views import query_value, resolver_set
from .wire import Input


def run(input_value: Input) -> JsonValue:
    answer: JsonValue = None
    match input_value["function"]:
        case "parse_user":
            user = input_value["query"]
            answer = query_value(
                USER_RESOLVER.query(
                    start_date=user["start_date"],
                    end_date=user["end_date"],
                    model=user["model"],
                    api_key=user["api_key"],
                    user_id=user["user_id"],
                    timezone=user["timezone"],
                    include_current_utc_day=user["include_current_utc_day"],
                )
            )
        case "parse_team":
            team = input_value["query"]
            answer = query_value(
                TEAM_RESOLVER.query(
                    team_ids=team["team_ids"],
                    start_date=team["start_date"],
                    end_date=team["end_date"],
                    model=team["model"],
                    api_key=team["api_key"],
                    exclude_team_ids=team["exclude_team_ids"],
                    timezone=team["timezone"],
                )
            )
        case "parse_tag":
            tag = input_value["query"]
            answer = query_value(
                TAG_RESOLVER.query(
                    start_date=tag["start_date"],
                    end_date=tag["end_date"],
                    model=tag["model"],
                    api_key=tag["api_key"],
                    tags=tag["tags"],
                    timezone=tag["timezone"],
                )
            )
        case "parse_organization":
            organization = input_value["query"]
            answer = query_value(
                ORGANIZATION_RESOLVER.query(
                    organization_ids=organization["organization_ids"],
                    start_date=organization["start_date"],
                    end_date=organization["end_date"],
                    model=organization["model"],
                    api_key=organization["api_key"],
                    exclude_organization_ids=organization["exclude_organization_ids"],
                    timezone=organization["timezone"],
                )
            )
        case "parse_customer":
            customer = input_value["query"]
            answer = query_value(
                CUSTOMER_RESOLVER.query(
                    end_user_ids=customer["end_user_ids"],
                    start_date=customer["start_date"],
                    end_date=customer["end_date"],
                    model=customer["model"],
                    api_key=customer["api_key"],
                    exclude_end_user_ids=customer["exclude_end_user_ids"],
                    timezone=customer["timezone"],
                )
            )
        case "parse_agent":
            agent = input_value["query"]
            answer = query_value(
                AGENT_RESOLVER.query(
                    agent_ids=agent["agent_ids"],
                    start_date=agent["start_date"],
                    end_date=agent["end_date"],
                    model=agent["model"],
                    api_key=agent["api_key"],
                    exclude_agent_ids=agent["exclude_agent_ids"],
                    timezone=agent["timezone"],
                )
            )
        case "dispatch_tag":
            tag = input_value["query"]
            tag_query = TAG_RESOLVER.query(
                start_date=tag["start_date"],
                end_date=tag["end_date"],
                model=tag["model"],
                api_key=tag["api_key"],
                tags=tag["tags"],
                timezone=tag["timezone"],
            )
            answer = asyncio.run(
                dispatch_value(input_value["caller"], TAG_RESOLVER, tag_query)
            )
        case "dispatch_customer":
            customer = input_value["query"]
            customer_query = CUSTOMER_RESOLVER.query(
                end_user_ids=customer["end_user_ids"],
                start_date=customer["start_date"],
                end_date=customer["end_date"],
                model=customer["model"],
                api_key=customer["api_key"],
                exclude_end_user_ids=customer["exclude_end_user_ids"],
                timezone=customer["timezone"],
            )
            answer = asyncio.run(
                dispatch_value(
                    input_value["caller"], CUSTOMER_RESOLVER, customer_query
                )
            )
        case "resolvers":
            answer = resolver_set()
    return answer
