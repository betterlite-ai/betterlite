use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_managed_records::lookup::ManagedFileRows;
use betterlite_core::api::batch_managed_records::{
    BatchFileIds, BatchManagedRecords, ScheduledJob, ScheduledJobs,
};
use betterlite_db::auxiliary_repository::bindings::ManagedFileTable;
use betterlite_db::auxiliary_repository::repository::PrismaTableRepository;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use crate::state::ServerState;
use crate::state::shared::shared_stores;

const INPUT: &str = "input_file_id";
const OUTPUT: &str = "output_file_id";
const ERROR: &str = "error_file_id";

// the batch routes register no scheduled job, so the batch cost poller never runs here
struct NoJobs;

impl ScheduledJobs for NoJobs {
    fn scheduled_job(&self, _name: &str) -> Option<ScheduledJob<'_>> {
        None
    }
}

// ensure_batch_response_managed_file_ids: a raw id a managed file row lists becomes that row's unified id
pub(super) async fn ensure_file_ids(server: &ServerState, body: &mut JsonValue) {
    // with no database prisma_client is None, so both lookups return before reading
    let Some(stores) = shared_stores(&server.shared) else {
        return;
    };
    let JsonValue::Object(fields) = body else {
        return;
    };
    let records = managed_records(server, &stores);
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

// ManagedFileRepository(prisma_client) without use_writer, so the find_first and find_many reads go to the reader
fn managed_records<'db>(
    server: &ServerState,
    stores: &'db RoutedStores,
) -> BatchManagedRecords<ManagedFileRows<'db>, NoJobs> {
    let repository = PrismaTableRepository::new(
        Some(stores.client()),
        redis_config_change_publisher(None),
        ManagedFileTable,
    );
    BatchManagedRecords {
        files: Some(ManagedFileRows { repository }),
        scheduler: Some(NoJobs),
        settings: server.config.sections.batch_managed_records,
    }
}
