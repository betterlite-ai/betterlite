use std::io;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use betterlite_db::daily_activity_contracts::{DailyActivityScope, ExportRow, ExportType};
use futures_util::{Stream, StreamExt as _, stream};

use crate::daily_activity_common::dependencies::DailyActivityDependencies;

use super::FileFormat;
use super::csv;
use super::wire;

// A repository failure as the stream carries it: LiteLLM lets the exception escape the async iterator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFailure {
    pub message: String,
}

pub type ExportRowStream = Pin<Box<dyn Stream<Item = Result<ExportRow, ExportFailure>> + Send>>;

// DailyActivityRepository.export_rows behind a trait, so the route can stream from a stub in tests.
pub trait ExportRepository: Send + Sync {
    fn export_rows(
        self: Arc<Self>,
        scope: DailyActivityScope,
        export_type: ExportType,
    ) -> ExportRowStream;
}

pub struct PostgresExportRepository {
    pub(crate) dependencies: DailyActivityDependencies,
}

impl ExportRepository for PostgresExportRepository {
    fn export_rows(
        self: Arc<Self>,
        scope: DailyActivityScope,
        export_type: ExportType,
    ) -> ExportRowStream {
        Box::pin(async_stream::stream! {
            let mut rows = self.dependencies.repository.export_rows(&scope, export_type);
            loop {
                match rows.next_row().await {
                    Ok(Some(row)) => yield Ok(row),
                    Ok(None) => break,
                    Err(error) => {
                        yield Err(ExportFailure {
                            message: error.to_string(),
                        });
                        break;
                    }
                }
            }
        })
    }
}

// _stream_export_rows: the CSV header or the JSON brackets, then one chunk per row, capped at max_rows.
pub fn chunks(
    file_format: FileFormat,
    first: Option<ExportRow>,
    rows: ExportRowStream,
    max_rows: usize,
) -> impl Stream<Item = Result<Bytes, io::Error>> + Send {
    async_stream::stream! {
        if file_format == FileFormat::Csv {
            yield Ok(Bytes::from(csv::header()));
        }
        if file_format == FileFormat::Json && first.is_none() {
            yield Ok(Bytes::from_static(b"[]"));
            return;
        }
        let mut source = stream::iter(first.map(Ok)).chain(rows).enumerate();
        while let Some((sent, item)) = source.next().await {
            let row = match item {
                Ok(row) => row,
                Err(failure) => {
                    yield Err(export_failure(failure.message));
                    return;
                }
            };
            if sent == max_rows {
                tracing::error!("Daily activity export stopped at {max_rows} rows");
                let message = format!("Daily activity export stopped at {max_rows} rows");
                yield Err(io::Error::other(message));
                return;
            }
            let chunk = match encode(file_format, &row, sent) {
                Ok(chunk) => chunk,
                Err(error) => {
                    yield Err(export_failure(error.to_string()));
                    return;
                }
            };
            yield Ok(Bytes::from(chunk));
        }
        if file_format == FileFormat::Json {
            yield Ok(Bytes::from_static(b"]"));
        }
    }
}

fn export_failure(message: String) -> io::Error {
    tracing::error!("Daily activity export stream failed: {message}");
    io::Error::other(message)
}

// A row the JSON wire form could not build: serde's own error, kept as the cause.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct EncodeError(#[from] serde_json::Error);

// The JSON array opens with the first row object and later objects carry the comma; CSV rows stand alone.
fn encode(file_format: FileFormat, row: &ExportRow, sent: usize) -> Result<String, EncodeError> {
    match file_format {
        FileFormat::Csv => Ok(csv::row(row)),
        FileFormat::Json => {
            let object = wire::row(row)?;
            Ok(if sent == 0 {
                format!("[{object}")
            } else {
                format!(",{object}")
            })
        }
    }
}
