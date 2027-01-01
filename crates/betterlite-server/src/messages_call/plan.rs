use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::outcome::MessagesRouting;

// _route_request_single_attempt's managed agents list (route_llm_request.py L607-L615)
const AGENT_ROUTE_TYPES: [&str; 5] = [
    "acreate_agent",
    "alist_agents",
    "aget_agent",
    "adelete_agent",
    "alist_agent_versions",
];

// route_request's interaction list (route_llm_request.py L600-L605): the router answers these before it reads the model
const INTERACTION_ROUTE_TYPES: [&str; 4] = [
    "acreate_interaction",
    "aget_interaction",
    "adelete_interaction",
    "acancel_interaction",
];

// route_request's no-model list (route_llm_request.py L616-L636), copied whole although the steps run only some of these
const NO_MODEL_ROUTE_TYPES: [&str; 17] = [
    "avideo_list",
    "avideo_status",
    "avideo_content",
    "avideo_remix",
    "avideo_create_character",
    "avideo_get_character",
    "avideo_edit",
    "avideo_extension",
    "avector_store_file_list",
    "avector_store_file_retrieve",
    "avector_store_file_content",
    "avector_store_file_delete",
    "acreate_skill",
    "alist_skills",
    "aget_skill",
    "adelete_skill",
    "aingest",
];

// route_request's with-or-without-model list (route_llm_request.py L660-L690), copied whole for the same reason
const MODEL_OPTIONAL_ROUTE_TYPES: [&str; 27] = [
    "amoderation",
    "aget_responses",
    "adelete_responses",
    "acancel_responses",
    "alist_input_items",
    "avector_store_create",
    "avector_store_search",
    "avector_store_retrieve",
    "avector_store_list",
    "avector_store_update",
    "avector_store_delete",
    "avector_store_file_create",
    "avector_store_file_list",
    "avector_store_file_retrieve",
    "avector_store_file_content",
    "avector_store_file_update",
    "avector_store_file_delete",
    "asearch",
    "acreate_container",
    "alist_containers",
    "aretrieve_container",
    "adelete_container",
    "aupload_container_file",
    "alist_container_files",
    "aretrieve_container_file",
    "adelete_container_file",
    "aretrieve_container_file_content",
];

const AGENT_REGISTRY_ROUTE_TYPES: [&str; 2] = ["agenerate_content", "agenerate_content_stream"];
const A2A_MODEL_PREFIX: &str = "a2a/";

// A bool in the route input; the newtype keeps struct_excessive_bools off a record that declares seven
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RouteFlag(pub bool);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagesRouteInput {
    pub model: Option<String>,
    pub has_model: bool,
    pub team_id: Option<String>,
    pub is_proxy_admin: bool,
    pub has_api_key_or_base: RouteFlag,
    pub has_user_config: RouteFlag,
    pub has_override: RouteFlag,
    pub skips_model_routing: RouteFlag,
    pub router_before_model: RouteFlag,
    pub direct_without_model: RouteFlag,
    pub model_optional: RouteFlag,
    pub agent_model: RouteFlag,
    pub user_model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessagesRoute {
    Router { specific_deployment: bool },
    Direct,
    UserConfig,
    Blocked,
    A2aAgent,
    MissingModel,
    NotFound,
}

const TEAM_ID_KEY: &str = "user_api_key_team_id";

// get_team_id_from_data: metadata wins when it holds the key, litellm_metadata otherwise
#[must_use]
pub fn team_id_from_data(data: &JsonMap) -> Option<String> {
    let metadata = data.get("metadata").and_then(JsonValue::as_object);
    let source = if metadata.is_some_and(|object| object.contains_key(TEAM_ID_KEY)) {
        metadata
    } else {
        data.get("litellm_metadata").and_then(JsonValue::as_object)
    };
    source?.get(TEAM_ID_KEY)?.as_str().map(str::to_owned)
}

// The request facts the route plan branches on
#[must_use]
pub fn route_input(
    route_type: &str,
    data: &JsonMap,
    is_proxy_admin: bool,
    user_model: Option<&str>,
) -> MessagesRouteInput {
    let model = data.get("model");
    // route_request reads data.get("model") is None or == "": an absent key, null and "" count, a model of another type does not
    let no_model =
        model.is_none_or(|value| value.is_null() || value.as_str().is_some_and(str::is_empty));
    MessagesRouteInput {
        model: model.and_then(JsonValue::as_str).map(str::to_owned),
        has_model: model.is_some(),
        team_id: team_id_from_data(data),
        is_proxy_admin,
        has_api_key_or_base: RouteFlag(
            data.contains_key("api_key") || data.contains_key("api_base"),
        ),
        has_user_config: RouteFlag(data.contains_key("user_config")),
        has_override: RouteFlag(data.contains_key("router_settings_override")),
        skips_model_routing: RouteFlag(AGENT_ROUTE_TYPES.contains(&route_type)),
        router_before_model: RouteFlag(INTERACTION_ROUTE_TYPES.contains(&route_type)),
        direct_without_model: RouteFlag(no_model && NO_MODEL_ROUTE_TYPES.contains(&route_type)),
        model_optional: RouteFlag(MODEL_OPTIONAL_ROUTE_TYPES.contains(&route_type)),
        agent_model: RouteFlag(
            AGENT_REGISTRY_ROUTE_TYPES.contains(&route_type)
                && model
                    .and_then(JsonValue::as_str)
                    .is_some_and(|name| name.starts_with(A2A_MODEL_PREFIX)),
        ),
        user_model: user_model.map(str::to_owned),
    }
}

// _route_request_single_attempt's anthropic_messages branches in LiteLLM's order
#[must_use]
pub fn plan_messages_route(
    input: &MessagesRouteInput,
    view: Option<&dyn MessagesRouting>,
) -> MessagesRoute {
    if input.agent_model.0 {
        return MessagesRoute::A2aAgent;
    }
    if input.has_api_key_or_base.0 {
        return callee(view);
    }
    if input.has_user_config.0 {
        return MessagesRoute::UserConfig;
    }
    if input.has_override.0 {
        return callee(view);
    }
    let Some(routing) = view else {
        return if input.user_model.is_some() {
            MessagesRoute::Direct
        } else {
            MessagesRoute::NotFound
        };
    };
    plan_with_router(input, routing)
}

const fn callee(view: Option<&dyn MessagesRouting>) -> MessagesRoute {
    if view.is_some() {
        return MessagesRoute::Router {
            specific_deployment: false,
        };
    }
    MessagesRoute::Direct
}

fn plan_with_router(input: &MessagesRouteInput, routing: &dyn MessagesRouting) -> MessagesRoute {
    // _raise_if_model_fully_blocked skips an empty and a non-string model
    if let Some(model) = input.model.as_deref()
        && !model.is_empty()
        && routing.all_blocked(model, input.team_id.as_deref())
    {
        return MessagesRoute::Blocked;
    }
    if input.router_before_model.0 {
        return MessagesRoute::Router {
            specific_deployment: false,
        };
    }
    if let Some(route) = unmodelled(input) {
        return route;
    }
    // LiteLLM reads data["model"] past here, which is a KeyError on a body without one
    if !input.has_model {
        return MessagesRoute::MissingModel;
    }
    if let Some(team_id) = input.team_id.as_deref()
        && routing
            .map_team_model(input.model.as_deref(), team_id)
            .is_some()
    {
        return MessagesRoute::Router {
            specific_deployment: false,
        };
    }
    if admin_public_or_recognized(input, routing) {
        return MessagesRoute::Router {
            specific_deployment: false,
        };
    }
    let Some(model) = input.model.as_deref() else {
        // A model that is not a string compares as absent from every list
        return plan_unlisted(routing, None, input.model_optional);
    };
    if routing.model_names_has(model) {
        return MessagesRoute::NotFound;
    }
    plan_unlisted(routing, Some(model), input.model_optional)
}

// route_request's lists that never read data["model"]: the agent methods go to the router, the no-model types to the SDK function
const fn unmodelled(input: &MessagesRouteInput) -> Option<MessagesRoute> {
    if input.skips_model_routing.0 {
        return Some(MessagesRoute::Router {
            specific_deployment: false,
        });
    }
    if input.direct_without_model.0 {
        return Some(MessagesRoute::Direct);
    }
    None
}

fn admin_public_or_recognized(input: &MessagesRouteInput, routing: &dyn MessagesRouting) -> bool {
    let Some(model) = input.model.as_deref() else {
        return false;
    };
    routing.is_recognized_model(model)
        || (input.is_proxy_admin
            && input.team_id.is_none()
            && !routing.model_names_has(model)
            && routing.team_public_model_names_has(model))
}

fn plan_unlisted(
    routing: &dyn MessagesRouting,
    model: Option<&str>,
    model_optional: RouteFlag,
) -> MessagesRoute {
    if routing.pass_through_all_models() {
        return MessagesRoute::Direct;
    }
    if routing.has_default_or_pattern() {
        return MessagesRoute::Router {
            specific_deployment: false,
        };
    }
    if let Some(name) = model
        && routing.is_deployment_name(name)
    {
        return MessagesRoute::Router {
            specific_deployment: true,
        };
    }
    // route_request's with-or-without-model list takes the router whatever the model, a non-string one included
    if model_optional.0 {
        return MessagesRoute::Router {
            specific_deployment: false,
        };
    }
    if model.is_some_and(|name| name.starts_with(A2A_MODEL_PREFIX)) {
        return MessagesRoute::A2aAgent;
    }
    MessagesRoute::NotFound
}
