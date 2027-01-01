use super::Purpose;
use crate::api::api_boundaries::ApiLimits;
use crate::api::file_upload_options::error::FileUploadOptionsError;
use crate::api::file_upload_options::managed::validate_managed_upload;
use crate::api::file_upload_options::{
    FileCreationParams, FileCreationRequest, extract_file_creation_params,
};
use crate::api::file_upload_validation::batch::check_batch_file_upload;
use crate::api::file_upload_validation::error::FileUploadValidationError;
use crate::api::file_upload_validation::failure::exception;
use crate::api::file_upload_validation::line_shape::LineShape;
use crate::api::file_upload_validation::source::FileBody;
use crate::api::file_upload_validation::upload::{
    ExtensionRule, check_extension, check_unsafe_filename, check_upload_file_size,
};
use crate::api::request_form::values::UploadFile;
use betterlite_config::sections::file_upload_validation::Settings;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_openai::files::records::FileUpload;
use std::io::Cursor;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Failure {
    #[error(transparent)]
    Request(#[from] FileUploadOptionsError),
    #[error(transparent)]
    Read(#[from] FileUploadValidationError),
    #[error(transparent)]
    Proxy(#[from] Box<ProxyException>),
}

pub struct Input<'form, 'request> {
    pub purpose: &'form str,
    pub targets: Option<Json>,
    pub storage: Option<&'form str>,
    pub request: FileCreationRequest<'request>,
    pub upload: &'form UploadFile,
}

pub struct Checked<'form> {
    pub purpose: Purpose<'form>,
    pub params: FileCreationParams,
    pub file: FileUpload,
}

impl<'form> Input<'form, '_> {
    pub fn validate(self, settings: &Settings, managed: bool) -> Result<Checked<'form>, Failure> {
        let filename = Some(self.upload.filename.as_str());
        if let Some(failure) = check_unsafe_filename(filename) {
            return Err(Failure::Proxy(Box::new(exception(failure.fields()))));
        }
        let bytes = self.bounded(settings.max_file_size_mb);
        let targets = self.targets.as_ref();
        let params = extract_file_creation_params(&self.request, None, targets, self.storage)?;
        validate_managed_upload(managed, &params.target_model_names, params.model.as_deref())?;
        let purpose = Purpose::try_from(self.purpose)?;
        let allowed = settings.allowed_file_extensions.as_deref();
        let blocked = settings.blocked_file_extensions.as_deref();
        let limit = settings.max_file_size_mb;
        let violation = check_upload_file_size(&mut FileBody::Bytes(bytes), limit)?
            .or_else(|| check_extension(filename, allowed, ExtensionRule::Allowed))
            .or_else(|| check_extension(filename, blocked, ExtensionRule::Blocked));
        if let Some(problem) = violation {
            return Err(Failure::Proxy(Box::new(exception(problem.fields()))));
        }
        Ok(Checked {
            purpose,
            params,
            file: FileUpload {
                filename: Some(self.upload.filename.clone()),
                content_type: self.upload.content_type.clone(),
                data: bytes.to_vec(),
            },
        })
    }

    pub(super) fn bounded(&self, limit: Option<i64>) -> &[u8] {
        let data = &self.upload.content;
        if self.purpose == "batch" {
            return data;
        }
        let end = limit
            .and_then(|size| usize::try_from(size).ok())
            .filter(|size| *size > 0)
            .and_then(|size| size.checked_mul(0x0010_0000))
            .and_then(|size| size.checked_add(1));
        end.and_then(|length| data.get(..length)).unwrap_or(data)
    }
}

pub fn validate_batch(
    file: FileUpload,
    limit: Option<i64>,
    passthrough: bool,
) -> Result<FileUpload, Failure> {
    let shape = if passthrough {
        LineShape::VertexPassthrough
    } else {
        LineShape::OpenAi
    };
    let mut source = Cursor::new(&file.data);
    let mut body = FileBody::Seekable(&mut source);
    let limits = ApiLimits::default();
    let name = file.filename.as_deref();
    if let Some(failure) = check_batch_file_upload(name, &mut body, limit, shape, limits)? {
        return Err(Failure::Proxy(Box::new(exception(failure.fields()))));
    }
    Ok(file)
}
