use self::error::NativeRerankError;
use self::native::NativeRerankSession;
use betterlite_error::error::ErrorClass;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::pipeline::RerankStepCall;
use indexmap::IndexMap;
use pyo3::prelude::*;

mod call;
pub(crate) mod convert;
pub(crate) mod error;
mod native;
mod operations;
mod options;
mod session;

// main.py's rerank entry points: one session, its two call methods and the exception every failure carries.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeRerankSession>()?;
    module.add(
        "NativeRerankError",
        module.py().get_type::<NativeRerankError>(),
    )?;
    Ok(())
}

// The rerank leg of a RAG query: litellm.arerank over the module settings the Python facade snapshots.
pub(crate) struct RagRerank {
    session: session::RerankSession,
    settings_text: String,
}

impl RagRerank {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(
        settings_text: &str,
        session_text: &str,
    ) -> Result<Self, error::SessionError> {
        let session = session::RerankSession::build(session_text)?;
        let _checked: convert::RerankSettingsWire = serde_json::from_str(settings_text)
            .map_err(|source| error::SessionError::from(convert::ConvertError::Json { source }))?;
        Ok(Self {
            session,
            settings_text: settings_text.to_owned(),
        })
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn rerank(
        &self,
        call: &RerankStepCall<'_>,
    ) -> Result<(RerankResponse, String), ErrorClass> {
        let settings: convert::RerankSettingsWire = serde_json::from_str(&self.settings_text)
            .map_err(|error| plain_error(&error.to_string()))?;
        let wire = convert::RerankCallWire {
            arguments: convert::RerankArguments {
                model: call.model.to_owned(),
                query: call.query.to_owned(),
                documents: call.documents.clone(),
                custom_llm_provider: None,
                top_n: call.top_n,
                rank_fields: None,
                return_documents: None,
                max_chunks_per_doc: None,
                max_tokens_per_doc: None,
            },
            kwargs: IndexMap::new(),
            settings,
        };
        let answer = call::call(&self.session, wire, call::Entry::Async)
            .await
            .map_err(|failure| match failure {
                error::CallFailure::Rerank(raised) => raised.class,
                error::CallFailure::Session(session) => plain_error(&session.to_string()),
            })?;
        Ok((answer.response, answer.provider))
    }
}
