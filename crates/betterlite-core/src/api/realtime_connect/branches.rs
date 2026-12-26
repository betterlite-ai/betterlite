pub(super) mod vertex;

use betterlite_azure::realtime::protocol::client_protocol;
use betterlite_config::api::realtime_connect::RealtimeConnectionSettings;
use betterlite_config::sections::xai_identity::Settings as XaiIdentitySettings;
use betterlite_openai::realtime::connect::DEFAULT_API_BASE;
use betterlite_openai::realtime::url::QueryParams;
use betterlite_openai::xai_identity::{self, KeyOrder};
use betterlite_openai::xai_realtime::connect::XAI_API_BASE;
use secrecy::{ExposeSecret as _, SecretString};

use super::dispatch::{Forwarding, Prepared, connection_args, connector_query};
use super::{
    AZURE_DEFAULT_API_VERSION, AzureAdTokenRequest, Branch, ConnectSources, RealtimeConnectCall,
    RealtimeConnectDispatch, RealtimeConnectError, RealtimeConnection,
};
use crate::api::realtime_http_calls::error::LiveReadError;
use crate::api::realtime_http_calls::provider::read_if_unset;

// OpenAI and xAI differ only in where their base and key come from; OpenAI's environment key is read per call before the branch
pub(super) enum DirectProvider {
    OpenAi {
        environment_key: Option<SecretString>,
    },
    Xai,
}

pub(super) fn connector<Config>(
    call: &RealtimeConnectCall<'_>,
    prepared: &Prepared,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    branch: Branch<Config>,
) -> RealtimeConnection<Config> {
    RealtimeConnection {
        args: connection_args(call, prepared, api_base, api_key, Forwarding::Connector),
        branch,
    }
}

pub(super) async fn azure_connection<Dispatch>(
    dispatch: &Dispatch,
    sources: ConnectSources<'_>,
    call: &RealtimeConnectCall<'_>,
    prepared: &Prepared,
) -> Result<RealtimeConnection<Dispatch::ProviderConfig>, RealtimeConnectError<Dispatch::Error>>
where
    Dispatch: RealtimeConnectDispatch,
{
    let (api_base, api_key) = azure_base_and_key(sources, call, prepared).await?;
    let api_version = azure_api_version(call);
    let query = prepared.query_params.as_ref().map(connector_query);
    let protocol = azure_protocol(sources.settings, call, query.as_ref());
    // a truthy key suppresses the Azure AD lookup entirely
    let azure_ad_token = if api_key.is_none() {
        dispatch.azure_ad_token(AzureAdTokenRequest {
            azure_ad_token: call.params.azure_ad_token.as_ref(),
            params: call.params,
        })?
    } else {
        None
    };
    Ok(connector(
        call,
        prepared,
        api_base,
        api_key,
        Branch::Azure {
            api_version,
            protocol,
            azure_ad_token,
        },
    ))
}

// AZURE_API_BASE, then AZURE_API_KEY, each read only when every value before it in its chain is unset
async fn azure_base_and_key(
    sources: ConnectSources<'_>,
    call: &RealtimeConnectCall<'_>,
    prepared: &Prepared,
) -> Result<(Option<String>, Option<SecretString>), LiveReadError> {
    let settings = sources.settings;
    let chained_base = first_text([
        prepared.dynamic_api_base.as_deref(),
        call.params.generic_api_base.as_deref(),
        settings.api_base.as_deref(),
    ]);
    let chained_key = first_secret([
        prepared.dynamic_api_key.as_ref(),
        settings.api_key.as_ref(),
        settings.openai_key.as_ref(),
    ]);
    let base_unset = chained_base.is_none();
    let environment_base = read_if_unset(sources.secrets, "AZURE_API_BASE", base_unset).await?;
    let key_unset = chained_key.is_none();
    let environment_key = read_if_unset(sources.secrets, "AZURE_API_KEY", key_unset).await?;
    Ok((
        chained_base.or_else(|| environment_base.map(|text| text.expose_secret().to_owned())),
        chained_key.or(environment_key),
    ))
}

fn azure_api_version(call: &RealtimeConnectCall<'_>) -> String {
    first_text([
        call.params.api_version.as_deref(),
        call.params.generic_api_version.as_deref(),
    ])
    .unwrap_or_else(|| String::from(AZURE_DEFAULT_API_VERSION))
}

fn azure_protocol(
    settings: &RealtimeConnectionSettings,
    call: &RealtimeConnectCall<'_>,
    query: Option<&QueryParams>,
) -> String {
    let configured = first_text([
        call.params.realtime_protocol.as_deref(),
        call.params.generic_realtime_protocol.as_deref(),
        settings.azure_realtime_protocol.as_deref(),
    ]);
    client_protocol(configured.as_deref(), query, call.client_sent_beta)
}

// OPENAI_API_KEY closes the OpenAI key chain, read only when the dynamic key and both globals are unset
pub(super) async fn openai_connection<Config>(
    sources: ConnectSources<'_>,
    call: &RealtimeConnectCall<'_>,
    prepared: &Prepared,
) -> Result<RealtimeConnection<Config>, LiveReadError> {
    let settings = sources.settings;
    let chained = first_secret([
        prepared.dynamic_api_key.as_ref(),
        settings.api_key.as_ref(),
        settings.openai_key.as_ref(),
    ]);
    let environment_key =
        read_if_unset(sources.secrets, "OPENAI_API_KEY", chained.is_none()).await?;
    Ok(direct_connection(
        DirectProvider::OpenAi { environment_key },
        settings,
        call,
        prepared,
    ))
}

pub(super) fn direct_connection<Config>(
    provider: DirectProvider,
    settings: &RealtimeConnectionSettings,
    call: &RealtimeConnectCall<'_>,
    prepared: &Prepared,
) -> RealtimeConnection<Config> {
    let dynamic = prepared.dynamic_api_base.as_deref();
    let generic = call.params.generic_api_base.as_deref();
    match provider {
        DirectProvider::OpenAi { environment_key } => {
            let api_base = first_text([dynamic, generic, settings.api_base.as_deref()])
                .unwrap_or_else(|| String::from(DEFAULT_API_BASE));
            let api_key = first_secret([
                prepared.dynamic_api_key.as_ref(),
                settings.api_key.as_ref(),
                settings.openai_key.as_ref(),
                environment_key.as_ref(),
            ]);
            connector(call, prepared, Some(api_base), api_key, Branch::OpenAi)
        }
        DirectProvider::Xai => {
            let api_base = first_text([dynamic, generic, settings.xai_api_base.as_deref()])
                .unwrap_or_else(|| String::from(XAI_API_BASE));
            let api_key = xai_api_key(settings, prepared);
            connector(call, prepared, Some(api_base), api_key, Branch::Xai)
        }
    }
}

fn xai_api_key(settings: &RealtimeConnectionSettings, prepared: &Prepared) -> Option<SecretString> {
    xai_identity::get_api_key(
        prepared.dynamic_api_key.as_ref(),
        KeyOrder::GenericBeforeEnvironment,
        &XaiIdentitySettings {
            xai_key: settings.xai_key.clone(),
            generic_api_key: settings.api_key.clone(),
            environment_key: settings.xai_api_key.clone(),
            api_base: settings.xai_api_base.clone(),
        },
    )
}

// bedrock reads the named api_base and api_key, with no generic or global fallback
pub(super) fn bedrock_connection<Config>(
    call: &RealtimeConnectCall<'_>,
    prepared: &Prepared,
) -> RealtimeConnection<Config> {
    let params = call.params;
    let api_base = first_text([
        prepared.dynamic_api_base.as_deref(),
        params.api_base.as_deref(),
    ]);
    let api_key = first_secret([prepared.dynamic_api_key.as_ref(), params.api_key.as_ref()]);
    let args = connection_args(call, prepared, api_base, api_key, Forwarding::Bedrock);
    RealtimeConnection {
        args,
        branch: Branch::Bedrock(Box::new(params.clone())),
    }
}

fn first_text<const N: usize>(candidates: [Option<&str>; N]) -> Option<String> {
    candidates
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_secret<const N: usize>(candidates: [Option<&SecretString>; N]) -> Option<SecretString> {
    candidates
        .into_iter()
        .flatten()
        .find(|value| !value.expose_secret().is_empty())
        .cloned()
}
