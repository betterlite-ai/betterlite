use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::{
    BackgroundScheduler, ExportJob, SpendExportKind, VantageSetup,
};
use crate::job_scheduler::JobSpec;
use crate::scheduled_job_stagger::NextRunTime;

pub(super) async fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    let exports = inputs.spend_exports.as_ref();
    let setup = exports.setup().await;
    if setup.cloudzero {
        insert(scheduler, exports.job(SpendExportKind::CloudZero).await)?;
    }
    insert(scheduler, exports.job(SpendExportKind::Focus).await)?;
    match setup.vantage {
        VantageSetup::Absent => {}
        VantageSetup::InDatabase => {
            exports.register_vantage_from_db().await;
            insert(scheduler, exports.job(SpendExportKind::Vantage).await)?;
        }
        VantageSetup::InConfig | VantageSetup::InConfigAndDatabase => {
            insert(scheduler, exports.job(SpendExportKind::Vantage).await)?;
        }
    }
    insert(scheduler, exports.job(SpendExportKind::Mavvrik).await)?;
    Ok(())
}

fn insert(
    scheduler: &mut dyn BackgroundScheduler,
    job: Option<ExportJob>,
) -> Result<(), BackgroundJobError> {
    let Some(export) = job else {
        return Ok(());
    };
    scheduler.insert_job(JobSpec {
        id: export.id,
        trigger: export.trigger,
        run: export.run,
        replace_existing: export.replace_existing,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: None,
        max_instances: None,
    })?;
    Ok(())
}
