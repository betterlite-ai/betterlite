#![cfg(test)]

use std::env::current_exe;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::thread;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

mod auth_pubsub;
mod capture_rate;
mod deployment_support;
mod object_reloads;
mod ptu_rollup;
mod spend_reports;
mod support;
mod sync_steps;
mod tuning_baseline;

#[cfg(target_os = "linux")]
#[test]
fn the_timezone_child_exits_when_its_owner_thread_ends() {
    let mut command = owned_command(Path::new("/bin/sleep"));
    command.arg("10");
    let mut child = thread::scope(|scope| {
        scope
            .spawn(|| {
                let process = command.spawn().unwrap();
                let executable = format!("/proc/{}/exe", process.id());
                let started = Instant::now();
                while !fs::read_link(&executable).is_ok_and(|path| path.ends_with("sleep")) {
                    assert!(started.elapsed() < Duration::from_secs(5));
                    thread::park_timeout(Duration::from_millis(5));
                }
                process
            })
            .join()
            .unwrap()
    });
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(9_i32));
}

#[cfg(target_os = "linux")]
fn owned_command(executable: &Path) -> Command {
    let mut command = Command::new("setpriv");
    command.args(["--pdeathsig", "KILL", "--"]).arg(executable);
    command
}

#[test]
fn monthly_reports_follow_the_host_timezone() {
    let executable = current_exe().unwrap();
    #[cfg(target_os = "linux")]
    let mut command = owned_command(&executable);
    #[cfg(not(target_os = "linux"))]
    let mut command = Command::new(executable);
    let output = command
        .arg("--exact")
        .arg("background_jobs::adapters::tests::spend_reports::monthly_delay_rolls_over_december_into_january")
        .env("TZ", "JST-9")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}
