use super::post;
use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_core::api::studio_bindings::{error::StudioBindingError, headers::header_map};
use betterlite_core::api::vertex_media_bindings::IMAGE_MIME;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams};
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::image_generation::{
    decode::decode_image_reply,
    reply::{ImageGenerationReply, ImageReplyError},
};
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_prompts::arguments::json::Object;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_gemini_edit::{
    self as gemini_edit, error::GeminiEditError, request::GeminiEditFile,
};
use betterlite_vertex::vertex_gemini_images::request::{
    // ast-grep-ignore: no-long-names
    transform_image_generation_request as gemini_generation_request,
};
use betterlite_vertex::vertex_gemini_images::response::{
    // ast-grep-ignore: no-long-names
    transform_image_generation_response as gemini_generation_response,
};
use betterlite_vertex::vertex_gemini_images::{self as gemini, error::GeminiImageError};
use betterlite_vertex::vertex_image_identity::{
    error::ImageIdentityError,
    settings::ImageIdentitySettings,
    target::{ImageTarget, ValidationRequest, complete_url, validate_environment},
};
use betterlite_vertex::vertex_image_policy::config::{
    EditConfig, GenerationConfig, edit_config, generation_config,
};
use betterlite_vertex::vertex_imagen_edit::{
    self as imagen_edit, error::ImagenEditError, input::ImagenFileInput,
};
use betterlite_vertex::vertex_imagen_generation::request::{
    // ast-grep-ignore: no-long-names
    transform_image_generation_request as imagen_generation_request,
};
use betterlite_vertex::vertex_imagen_generation::response::{
    // ast-grep-ignore: no-long-names
    transform_image_generation_response as imagen_generation_response,
};
use betterlite_vertex::vertex_imagen_generation::{
    self as imagen, error::ImagenGenerationError, response::ImagenGenerationResponse,
};
use std::time::Duration;
use url::Url;
mod error;
mod tests;

pub struct Image<'call> {
    pub target: ImageTarget<'call>,
    pub identity: &'call ImageIdentitySettings,
    pub shaping: &'call Settings,
    pub timeout: Duration,
    pub created: i64,
}

pub enum Action<'call> {
    Generate {
        prompt: &'call str,
        litellm_params: Option<&'call Json>,
    },
    Edit {
        prompt: Option<&'call str>,
        images: &'call [ImageEditFile],
        mask: Option<&'call ImageEditFile>,
    },
}

enum Dialect {
    Generate(GenerationConfig),
    Edit(EditConfig),
}

struct Prepared {
    url: String,
    body: Vec<u8>,
    dialect: Dialect,
}

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Headers(#[from] StudioBindingError),
    #[error(transparent)]
    Identity(#[from] ImageIdentityError),
    #[error(transparent)]
    Imagen(#[from] ImagenGenerationError),
    #[error(transparent)]
    ImagenEdit(#[from] ImagenEditError),
    #[error(transparent)]
    Gemini(#[from] GeminiImageError),
    #[error(transparent)]
    GeminiEdit(#[from] GeminiEditError),
    #[error(transparent)]
    Reply(#[from] ImageReplyError),
    #[error("the image request or response could not be encoded")]
    Encode(#[from] serde_json::Error),
}

impl Image<'_> {
    pub async fn execute<Transport: TranscriptionTransport>(
        &self,
        transport: &Transport,
        cache: &CredentialCache,
        action: Action<'_>,
        options: &ImageParams,
    ) -> Result<(ImageGenerationReply, Json), ImageError> {
        let auth = ValidationRequest {
            params: self.target.params,
            api_base: self.target.api_base,
            params_api_base: None,
            headers: &ImageHeaders::new(),
        };
        let headers = validate_environment(cache, self.identity, &auth).await?;
        let prepared = self.prepare(action, options)?;
        let url = Url::parse(&prepared.url)?;
        let reply = post(
            transport,
            url,
            header_map(&headers)?,
            prepared.body,
            self.timeout,
        )
        .await?;
        prepared.dialect.decode(&reply, self.created)
    }

    fn prepare(&self, action: Action<'_>, options: &ImageParams) -> Result<Prepared, ImageError> {
        let (dialect, body) = match action {
            Action::Generate {
                prompt,
                litellm_params,
            } => self.prepare_generate(prompt, litellm_params, options)?,
            Action::Edit {
                prompt,
                images,
                mask,
            } => self.prepare_edit(prompt, images, mask, options)?,
        };
        let url = dialect.target_url(self.identity, &self.target)?;
        Ok(Prepared { url, body, dialect })
    }

    fn prepare_generate(
        &self,
        prompt: &str,
        litellm_params: Option<&Json>,
        options: &ImageParams,
    ) -> Result<(Dialect, Vec<u8>), ImageError> {
        let selected = generation_config(self.target.model);
        let body = match selected {
            GenerationConfig::Gemini => {
                let mapped = gemini::options::map_openai_params(
                    &convert(options)?,
                    &Object::new(),
                    self.shaping,
                )?;
                let request = gemini_generation_request(prompt, &mapped.params)?;
                serde_json::to_vec(&request)?
            }
            GenerationConfig::Imagen => {
                let mapped = imagen::options::map_openai_params(options, &ImageParams::new())?;
                let request = imagen_generation_request(prompt, &mapped, litellm_params);
                serde_json::to_vec(&request)?
            }
        };
        Ok((Dialect::Generate(selected), body))
    }

    fn prepare_edit(
        &self,
        prompt: Option<&str>,
        images: &[ImageEditFile],
        mask: Option<&ImageEditFile>,
        options: &ImageParams,
    ) -> Result<(Dialect, Vec<u8>), ImageError> {
        let selected = edit_config(self.target.model);
        let body = match selected {
            EditConfig::Gemini => {
                let mapped = gemini_edit::options::map_openai_params(options)?;
                let mut records: Vec<_> = images
                    .iter()
                    .map(|file| Some(GeminiEditFile::Bytes(file.content.as_slice())))
                    .collect();
                let (payload, _files) = gemini_edit::request::transform_image_edit_request(
                    prompt,
                    &mut records,
                    &mapped,
                    &IMAGE_MIME,
                )?;
                serde_json::to_vec(&payload)?
            }
            EditConfig::Imagen => self.imagen_body(prompt, images, mask, options)?,
        };
        Ok((Dialect::Edit(selected), body))
    }

    fn imagen_body(
        &self,
        prompt: Option<&str>,
        images: &[ImageEditFile],
        mask: Option<&ImageEditFile>,
        options: &ImageParams,
    ) -> Result<Vec<u8>, ImagenEditError> {
        let mapped = imagen_edit::options::map_openai_params(options)?;
        let bytes = |file: &ImageEditFile| ImagenFileInput::Bytes(file.content.clone());
        let mut records: Vec<_> = images.iter().map(|file| Some(bytes(file))).collect();
        let uploads = Some(records.as_mut_slice());
        let mut stencil = mask.map(bytes);
        let (payload, _files) = imagen_edit::request::transform_image_edit_request(
            prompt,
            uploads,
            stencil.as_mut(),
            &mapped,
            self.shaping.max_recurse_depth,
        )?;
        Ok(payload.into_bytes())
    }
}
impl Dialect {
    fn target_url(
        &self,
        identity: &ImageIdentitySettings,
        target: &ImageTarget<'_>,
    ) -> Result<String, ImageError> {
        match self {
            Self::Generate(GenerationConfig::Gemini) | Self::Edit(EditConfig::Gemini) => {
                complete_url(identity, target).map_err(ImageError::from)
            }
            Self::Generate(GenerationConfig::Imagen) => {
                imagen::target::predict_url(identity, target).map_err(ImageError::from)
            }
            Self::Edit(EditConfig::Imagen) => {
                imagen_edit::target::predict_url(identity, target).map_err(ImageError::from)
            }
        }
    }

    fn decode(
        &self,
        reply: &UpstreamResponse,
        created: i64,
    ) -> Result<(ImageGenerationReply, Json), ImageError> {
        let normalized = match self {
            Self::Generate(GenerationConfig::Gemini) => {
                let response = gemini_generation_response(reply)?;
                serde_json::to_vec(&response)?
            }
            Self::Generate(GenerationConfig::Imagen) => {
                let mut images = ImagenGenerationResponse::default();
                imagen_generation_response(reply, &mut images)?;
                serde_json::to_vec(&images)?
            }
            Self::Edit(EditConfig::Gemini) => serde_json::to_vec(
                &gemini_edit::response::transform_image_edit_response(reply)?,
            )?,
            Self::Edit(EditConfig::Imagen) => serde_json::to_vec(
                &imagen_edit::response::transform_image_edit_response(reply, created)?,
            )?,
        };
        let response = decode_image_reply(&normalized, created)?;
        let mut body = convert(&response)?;
        if let Json::Object(fields) = &mut body
            && let Some(Json::Object(usage)) = fields.get_mut("usage")
        {
            for alias in [
                "prompt_tokens",
                "prompt_tokens_details",
                "completion_tokens",
                "completion_tokens_details",
            ] {
                usage.shift_remove(alias);
            }
        }
        Ok((response, body))
    }
}
