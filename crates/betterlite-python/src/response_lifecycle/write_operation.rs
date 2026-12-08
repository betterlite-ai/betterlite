use super::convert;
use super::error::Failure;
use super::operations::{CALL_TYPE, read_answer, write_service};
use super::session::LifecycleCore;

#[derive(Clone, Copy)]
pub(super) enum WriteKind {
    Delete,
    ADelete,
    Cancel,
    ACancel,
}

// delete_responses and cancel_responses: one write each, with the async twins awaiting the same sync entry.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn write_operation(
    core: &LifecycleCore,
    text: &str,
    kind: WriteKind,
) -> Result<String, Failure> {
    let call = convert::write_call(text)?;
    let config = core.write_config();
    let service = write_service(core, &config);
    let mut logging = core.logging(None, CALL_TYPE)?;
    let env = core.pre_post();
    match kind {
        WriteKind::Delete => {
            let record = service.delete_responses(&call, &mut logging, &env).await?;
            serde_json::to_string(&record).map_err(|source| Failure::Encode { source })
        }
        WriteKind::ADelete => {
            let record = service.adelete_responses(&call, &mut logging, &env).await?;
            serde_json::to_string(&record).map_err(|source| Failure::Encode { source })
        }
        WriteKind::Cancel => {
            let reply = service.cancel_responses(&call, &mut logging, &env).await?;
            let provider =
                convert::decoded_provider(&call.response_id, call.custom_llm_provider.as_deref());
            read_answer(&reply, &provider)
        }
        WriteKind::ACancel => {
            let reply = service.acancel_responses(&call, &mut logging, &env).await?;
            let provider =
                convert::decoded_provider(&call.response_id, call.custom_llm_provider.as_deref());
            read_answer(&reply, &provider)
        }
    }
}
