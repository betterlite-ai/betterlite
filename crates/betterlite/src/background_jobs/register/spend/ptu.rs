use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::job_scheduler::JobSpec;
use crate::job_scheduler::triggers::{CronTrigger, CronZone};
use crate::scheduled_job_stagger::NextRunTime;

pub(super) async fn register(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
) -> Result<(), BackgroundJobError> {
    let Some(registration) = inputs.ptu_rollup.registration().await else {
        return Ok(());
    };
    let trigger = CronTrigger::from_crontab(registration.schedule.crontab, CronZone::Utc)?;
    scheduler.insert_job(JobSpec {
        id: registration.schedule.id.to_owned(),
        trigger: Box::new(trigger),
        run: registration.run,
        replace_existing: registration.schedule.replace_existing,
        next_run_time: NextRunTime::Unset,
        misfire_grace_seconds: registration.schedule.misfire_grace_seconds,
        max_instances: None,
    })?;
    Ok(())
}
