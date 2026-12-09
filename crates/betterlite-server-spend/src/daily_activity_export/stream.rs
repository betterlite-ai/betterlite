use std::io;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use betterlite_db::daily_activity_contracts::{DailyActivityScope, ExportRow, ExportType};
use futures_util::{Stream, StreamExt as _};

use crate::daily_activity_common::dependencies::DailyActivityDependencies;

use super::FileFormat;
use super::csv;
use super::wire;

// A repository failure as the stream carries it: LiteLLM lets the exception escape the async iterator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFailure {
    pub message: String,
}

impl ExportFailure {
    #[must_use]
    pub const fn new(message: String) -> Self {
        Self { message }
    }

    #[must_use]
    pub fn into_io(self) -> io::Error {
        io::Error::other(self.message)
    }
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
    dependencies: DailyActivityDependencies,
}

impl PostgresExportRepository {
    #[must_use]
    pub const fn new(dependencies: DailyActivityDependencies) -> Self {
        Self { dependencies }
    }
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
                        yield Err(ExportFailure::new(error.to_string()));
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
        let mut source = rows;
        if file_format == FileFormat::Csv {
            yield Ok(Bytes::from(csv::header()));
        } else if first.is_none() {
            yield Ok(Bytes::from_static(b"[]"));
            return;
        }
        let Some(first_row) = first else {
            return;
        };
        let mut pending = Some(first_row);
        let mut sent = 0_usize;
        loop {
            let row = match pending.take() {
                Some(row) => row,
                None => match source.next().await {
                    Some(Ok(row)) => row,
                    Some(Err(failure)) => {
                        tracing::error!("Daily activity export stream failed: {}", failure.message);
                        yield Err(failure.into_io());
                        return;
                    }
                    None => break,
                },
            };
            if sent == max_rows {
                tracing::error!("Daily activity export stopped at {max_rows} rows");
                let message = format!("Daily activity export stopped at {max_rows} rows");
                yield Err(io::Error::other(message));
                return;
            }
            let chunk = match encode(file_format, &row, sent) {
                Ok(chunk) => chunk,
                Err(message) => {
                    tracing::error!("Daily activity export stream failed: {message}");
                    yield Err(io::Error::other(message));
                    return;
                }
            };
            sent += 1;
            yield Ok(Bytes::from(chunk));
        }
        if file_format == FileFormat::Json {
            yield Ok(Bytes::from_static(b"]"));
        }
    }
}

// The JSON array opens with the first row object and later objects carry the comma; CSV rows stand alone.
fn encode(file_format: FileFormat, row: &ExportRow, sent: usize) -> Result<String, String> {
    match file_format {
        FileFormat::Csv => Ok(csv::row(row)),
        FileFormat::Json => {
            let object = wire::row(row).map_err(|error| error.to_string())?;
            Ok(if sent == 0 {
                format!("[{object}")
            } else {
                format!(",{object}")
            })
        }
    }
}
