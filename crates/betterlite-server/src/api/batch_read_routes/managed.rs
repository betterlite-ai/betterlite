use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_managed_records::lookup::ManagedFileRows;
use betterlite_core::api::batch_managed_records::{
    BatchFileIds, BatchManagedRecords, ScheduledJob, ScheduledJobs,
};
use betterlite_db::auxiliary_repository::bindings::ManagedFileTable;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, PrismaTableRepository};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use crate::state::ServerState;

const INPUT: &str = "input_file_id";
const OUTPUT: &str = "output_file_id";
const ERROR: &str = "error_file_id";

// the batch routes start no scheduler, so the batch cost poller never runs here
enum NoJobs {}

impl ScheduledJobs for NoJobs {
    fn scheduled_job(&self, _name: &str) -> Option<ScheduledJob<'_>> {
        match *self {}
    }
}

// ensure_batch_response_managed_file_ids: a raw id a managed file row lists becomes that row's unified id
pub(super) async fn ensure_file_ids(server: &ServerState, body: &mut JsonValue) {
    // with no database prisma_client is None, so both lookups return before reading
    let Some(store) = server.shared.db.as_deref() else {
        return;
    };
    let JsonValue::Object(fields) = body else {
        return;
    };
    let availability = Availability::default();
    let records = managed_records(server, store, &availability);
    let text = |name: &str| {
        fields
            .get(name)
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
    };
    let files = BatchFileIds {
        input_file_id: text(INPUT),
        output_file_id: text(OUTPUT),
        error_file_id: text(ERROR),
    };
    let ensured = records.ensure(&files).await;
    let resolved = [
        (INPUT, ensured.input_file_id),
        (OUTPUT, ensured.output_file_id),
        (ERROR, ensured.error_file_id),
    ];
    for (name, ensured_id) in resolved {
        if let Some(id) = ensured_id {
            fields.insert(name.to_owned(), JsonValue::String(id));
        }
    }
}

// the managed file rows over the server's one store, which serves reads and writes alike
fn managed_records<'db>(
    server: &ServerState,
    store: &'db PostgresStore,
    availability: &'db Availability,
) -> BatchManagedRecords<ManagedFileRows<'db>, NoJobs> {
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability,
    };
    let repository = PrismaTableRepository::new(
        Some(client),
        redis_config_change_publisher(None),
        ManagedFileTable,
    );
    BatchManagedRecords {
        files: Some(ManagedFileRows { repository }),
        scheduler: None,
        settings: server.config.sections.batch_managed_records.clone(),
    }
}
