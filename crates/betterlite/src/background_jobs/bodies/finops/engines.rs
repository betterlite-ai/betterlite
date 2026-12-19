use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::aws_credentials::AwsCredentials;
use betterlite_logging::finops::focus::destinations::factory::destination::Destination;
use betterlite_logging::finops::focus::destinations::factory::error::FactoryError;
use betterlite_logging::finops::focus::destinations::factory::{
    DestinationProvider as _, FocusDestinationFactory,
};
use betterlite_logging::finops::focus::engine::filename::FilenameError;
use betterlite_logging::finops::focus::engine::source::{
    PostgresUsageSource, UsageSource as _, UsageSourceError,
};
use betterlite_logging::finops::focus::engine::{
    ExportError, ExportSettings, FocusExportEngine, build_filename, build_payload,
};
use betterlite_logging::finops::metering::clock::SystemClock as MeteringSystemClock;
use betterlite_logging::finops::vantage::sender::{DEFAULT_UPLOAD_TIMEOUT, HttpCsvSender};
use betterlite_logging::focus_records::destinations::{FocusDestination, FocusTimeWindow};
use betterlite_logging::focus_records::serializers::{FocusFormat, SerializeError};
use betterlite_logging::focus_records::table::FocusTable;
use betterlite_logging::focus_records::transformer::{TransformError, UsageRow, transform};
use betterlite_logging::gcs_client::gcs_storage_auth::environment_source::EnvironmentSource;
use betterlite_logging::gcs_client::gcs_storage_auth::error::GcsClientError;
use betterlite_logging::gcs_client::gcs_storage_auth::initialization_behaviors::initialize;
use betterlite_logging::gcs_logger::auth::GoogleCloudAuth;
use betterlite_logging::gcs_logger::transport::PooledGcsClient;
use betterlite_logging::mavvrik_delivery::api::MetricsMarker;
use betterlite_logging::mavvrik_delivery::destination::FocusMavvrikDestination;
use betterlite_logging::mavvrik_delivery::error::MavvrikDeliveryError;
use betterlite_logging::mavvrik_delivery::http_transport::{
    DEFAULT_BODY_LIMIT, HttpTransport, HttpTransportError,
};
use betterlite_logging::s3_transport::signing::{Clock as S3Clock, SystemClock as S3SystemClock};
use betterlite_logging::s3_transport::transport::{HttpS3Client, S3HttpClient};
use betterlite_server_spend::finops::focus::export::FocusEngineFactory;
use betterlite_server_spend::finops::mavvrik::export::{MavvrikEngineFactory, MavvrikExporter};
use chrono::{DateTime, Utc};

pub type ProductionDestination =
    Destination<GoogleCloudAuth, PooledGcsClient, HttpCsvSender, HttpTransport>;
pub type FocusDestinationFactoryType =
    FocusDestinationFactory<GoogleCloudAuth, PooledGcsClient, HttpCsvSender, HttpTransport>;
pub type ProductionEngine =
    FocusExportEngine<ProductionDestination, PostgresUsageSource, MeteringSystemClock>;
pub type ProductionError =
    ExportError<<ProductionDestination as FocusDestination>::Error, UsageSourceError>;

#[derive(Clone)]
pub(super) struct EngineParts {
    environment: Arc<BTreeMap<String, String>>,
    client: Arc<ProxiedClient>,
    aws: Arc<AwsCredentialChain>,
    store: Arc<PostgresStore>,
}

impl EngineParts {
    fn new(
        environment: Arc<BTreeMap<String, String>>,
        client: Arc<ProxiedClient>,
        aws: Arc<AwsCredentialChain>,
        store: Arc<PostgresStore>,
    ) -> Self {
        Self {
            environment,
            client,
            aws,
            store,
        }
    }

    pub(super) fn destination_factory(
        &self,
    ) -> Result<FocusDestinationFactoryType, GcsClientError<GoogleCloudAuth, PooledGcsClient>> {
        let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::clone(&self.environment);
        let gcs_source: Arc<dyn EnvironmentSource> = Arc::clone(&self.environment);
        let credentials: Arc<dyn AwsCredentials> = Arc::clone(&self.aws);
        let s3_transport: Arc<dyn S3HttpClient> = Arc::new(HttpS3Client {
            client: self.client.as_ref().clone(),
        });
        let s3_time: Arc<dyn S3Clock> = Arc::new(S3SystemClock);
        let bucket = initialize(
            gcs_source,
            None,
            GoogleCloudAuth::default(),
            PooledGcsClient {
                client: self.client.as_ref().clone(),
            },
        )?;
        Ok(FocusDestinationFactory {
            environment: lookup,
            s3_http: s3_transport,
            s3_clock: s3_time,
            aws: credentials,
            gcs: bucket,
            vantage: HttpCsvSender {
                client: self.client.as_ref().clone(),
                deadline: DEFAULT_UPLOAD_TIMEOUT,
            },
            mavvrik: HttpTransport {
                client: self.client.as_ref().clone(),
                body_limit: DEFAULT_BODY_LIMIT,
            },
        })
    }
}

#[derive(Clone)]
pub struct FocusEngines {
    pub(super) parts: EngineParts,
}

impl FocusEngines {
    pub fn new(
        environment: Arc<BTreeMap<String, String>>,
        client: Arc<ProxiedClient>,
        aws: Arc<AwsCredentialChain>,
        store: Arc<PostgresStore>,
    ) -> Self {
        Self {
            parts: EngineParts::new(environment, client, aws, store),
        }
    }
}

impl FocusEngineFactory for FocusEngines {
    type Engine = ProductionEngine;

    fn create(&self, settings: ExportSettings) -> Result<ProductionEngine, ProductionError> {
        let factory = self.parts.destination_factory()?;
        FocusExportEngine::new(
            settings,
            factory,
            PostgresUsageSource {
                store: self.parts.store.as_ref().clone(),
            },
            MeteringSystemClock,
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MavvrikEngineError {
    #[error("the FOCUS destination could not be initialized")]
    DestinationSetup(#[from] GcsClientError<GoogleCloudAuth, PooledGcsClient>),
    #[error("the Mavvrik FOCUS destination could not be created")]
    Destination(#[from] FactoryError),
    #[error(
        "the FOCUS destination factory returned the {destination} destination instead of Mavvrik"
    )]
    UnexpectedDestination { destination: &'static str },
    #[error("the FOCUS usage data could not be read")]
    Source(#[source] UsageSourceError),
    #[error("the FOCUS usage data could not be normalized")]
    Transform(#[from] TransformError),
    #[error("the FOCUS export could not be serialized")]
    Serialize(#[from] SerializeError),
    #[error("the FOCUS export filename could not be built")]
    Filename(#[from] FilenameError),
    #[error("the FOCUS export could not be delivered")]
    Delivery(#[source] MavvrikDeliveryError<HttpTransportError>),
}

pub struct MavvrikEngine {
    format: FocusFormat,
    destination: FocusMavvrikDestination<HttpTransport>,
    source: PostgresUsageSource,
    transform: fn(&[UsageRow]) -> Result<FocusTable, TransformError>,
}

impl MavvrikEngine {
    fn new(destination: FocusMavvrikDestination<HttpTransport>, store: PostgresStore) -> Self {
        Self {
            format: FocusFormat::Csv,
            destination,
            source: PostgresUsageSource { store },
            transform,
        }
    }
}

impl MavvrikExporter for MavvrikEngine {
    type Error = MavvrikEngineError;

    async fn metrics_marker(&self) -> Result<MetricsMarker, MavvrikEngineError> {
        self.destination
            .get_metrics_marker()
            .await
            .map_err(MavvrikEngineError::Delivery)
    }

    async fn usage_rows(
        &self,
        limit: i64,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> Result<Vec<UsageRow>, MavvrikEngineError> {
        self.source
            .usage_data(Some(limit), Some(start_time), Some(end_time))
            .await
            .map_err(MavvrikEngineError::Source)
    }

    fn payload(&self, rows: &[UsageRow]) -> Result<Vec<u8>, MavvrikEngineError> {
        let Some(payload) = build_payload::<MavvrikEngineError>(self.format, self.transform, rows)?
        else {
            return Ok(Vec::new());
        };
        Ok(payload)
    }

    fn filename(&self, window: &FocusTimeWindow) -> Result<String, MavvrikEngineError> {
        build_filename(self.format, window).map_err(MavvrikEngineError::Filename)
    }

    async fn deliver(
        &self,
        content: &[u8],
        window: &FocusTimeWindow,
        filename: &str,
    ) -> Result<(), MavvrikEngineError> {
        self.destination
            .deliver(content, window, filename)
            .await
            .map_err(MavvrikEngineError::Delivery)
    }
}

#[derive(Clone)]
pub struct MavvrikEngines {
    parts: EngineParts,
}

impl MavvrikEngines {
    pub fn new(
        environment: Arc<BTreeMap<String, String>>,
        client: Arc<ProxiedClient>,
        aws: Arc<AwsCredentialChain>,
        store: Arc<PostgresStore>,
    ) -> Self {
        Self {
            parts: EngineParts::new(environment, client, aws, store),
        }
    }
}

impl MavvrikEngineFactory for MavvrikEngines {
    type Engine = MavvrikEngine;

    fn create(&self, settings: ExportSettings) -> Result<MavvrikEngine, MavvrikEngineError> {
        let factory = self.parts.destination_factory()?;
        let created = factory
            .create("mavvrik", &settings.prefix, &settings.destination_config)
            .map_err(MavvrikEngineError::Destination)?;
        let destination = into_mavvrik(created)?;
        Ok(MavvrikEngine::new(
            destination,
            self.parts.store.as_ref().clone(),
        ))
    }
}

pub(super) fn into_mavvrik(
    destination: ProductionDestination,
) -> Result<FocusMavvrikDestination<HttpTransport>, MavvrikEngineError> {
    match destination {
        Destination::Mavvrik(mavvrik) => Ok(mavvrik),
        Destination::S3(_) => Err(MavvrikEngineError::UnexpectedDestination { destination: "s3" }),
        Destination::Gcs(_) => {
            Err(MavvrikEngineError::UnexpectedDestination { destination: "gcs" })
        }
        Destination::Vantage(_) => Err(MavvrikEngineError::UnexpectedDestination {
            destination: "vantage",
        }),
    }
}
