use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::rag::ingestion::ocr::{OcrError, OcrOperation, OcrRequest, OcrResponse};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::AttemptScope;
use serde::Deserialize;

use crate::app::inference::router_calls::router_calls;
use crate::state::ServerState;

// base_ingestion's router.aocr: the aocr call type through the router the proxy serves at the call
pub(super) struct RouterOcr(pub(super) Arc<ServerState>);

#[derive(Deserialize)]
struct Recognized {
    pages: Vec<RecognizedPage>,
}

#[derive(Deserialize)]
struct RecognizedPage {
    markdown: String,
}

#[async_trait]
impl OcrOperation for RouterOcr {
    async fn aocr(&self, request: OcrRequest) -> Result<OcrResponse, OcrError> {
        let failed = |message: String| OcrError::Failed { message };
        let calls = router_calls(&self.0).map_err(|error| failed(error.to_string()))?;
        let kind = request.document.kind.wire_name();
        let document = RequestMap::from([
            (String::from("type"), Json::Text(kind.to_owned())),
            (kind.to_owned(), Json::Text(request.document.data_url)),
        ]);
        let arguments = RequestMap::from([
            (String::from("model"), Json::Text(request.model)),
            (String::from("document"), Json::Object(document)),
        ]);
        let aocr = <&str>::from(CallType::Aocr);
        let scope = AttemptScope::default();
        let outcome = Box::pin(
            calls
                .generic
                .dispatch_generic_call_type(aocr, arguments, &scope),
        )
        .await
        .map_err(|error| failed(error.to_string()))?;
        let GenericOutcome::Json(body) = outcome else {
            return Err(failed(String::from(
                "the router answered aocr without a JSON body",
            )));
        };
        let parsed: Recognized = serde_json::to_value(&body)
            .and_then(serde_json::from_value)
            .map_err(|error| failed(error.to_string()))?;
        let pages = parsed.pages.into_iter().map(|page| page.markdown).collect();
        Ok(OcrResponse::from_pages(pages))
    }
}
