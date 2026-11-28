// LiteLLM's LITELLM_PROXY_ADMIN_NAME: the user id the master key acts as, and the creator an admin write records
pub const LITELLM_PROXY_ADMIN_NAME: &str = "default_user_id";

// LiteLLM's LITELLM_PROXY_MASTER_KEY_ALIAS: what its auth record carries in place of the key, so the key never reaches a log or a spend row
pub const LITELLM_PROXY_MASTER_KEY_ALIAS: &str = "litellm_proxy_master_key";
