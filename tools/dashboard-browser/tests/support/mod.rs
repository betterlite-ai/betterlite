use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use betterlite_postgres_fixture::seed::{DatabaseFixture, FixtureSeed};
use clap::Parser as _;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::TempDir;

pub(crate) const UI_USERNAME: &str = "admin";
pub(crate) const UI_PASSWORD: &str = "dashboard-browser-password";
pub(crate) const MASTER_KEY: &str = "sk-dashboard-browser-master";
const PROVIDER_KEY: &str = "sk-provider-mock-unused";

const READY_TIMEOUT: Duration = Duration::from_secs(120);
const BROWSER_TIMEOUT: Duration = Duration::from_mins(15);
const POLL: Duration = Duration::from_millis(250);

// browser-check.sh sets every value; a missing one fails the test instead of skipping it
#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    postgres: String,
    #[arg(long, env = "BETTERLITE_DASHBOARD_BIN")]
    binary: PathBuf,
    #[arg(long, env = "PLAYWRIGHT_BROWSERS_PATH")]
    browsers: PathBuf,
}

pub(crate) struct ProxySpec<'spec> {
    pub(crate) config: &'spec str,
    pub(crate) root_path: &'spec str,
    pub(crate) env: &'spec [(&'spec str, &'spec str)],
}

struct Gateway {
    child: Child,
    log: PathBuf,
}

// One seeded database and a temporary folder shared by the gateways a test starts in turn.
pub(crate) struct Dashboard {
    environment: Environment,
    database: Option<PostgresFixture>,
    gateway: Option<Gateway>,
    directory: TempDir,
    // every gateway sends its OpenAI calls here, where a spec that needs a provider starts shared/provider.ts
    provider: u16,
}

impl Dashboard {
    pub(crate) fn provision(seed: FixtureSeed) -> Self {
        let environment = Environment::try_parse_from(["dashboard-browser"])
            .expect("browser-check.sh sets POSTGRES_TEST_URL, BETTERLITE_DASHBOARD_BIN and PLAYWRIGHT_BROWSERS_PATH");
        assert!(
            environment.binary.is_file(),
            "{} is not a built betterlite",
            environment.binary.display()
        );
        let bundle = environment
            .binary
            .with_file_name("ui")
            .join(".litellm_ui_ready");
        assert!(
            bundle.is_file(),
            "no installed dashboard bundle at {}",
            bundle.display()
        );
        assert!(
            environment.browsers.is_dir(),
            "no Playwright browsers at {}",
            environment.browsers.display()
        );
        let url = SecretString::from(environment.postgres.clone());
        let database = PostgresFixture::provision_pinned_sync(
            Some(&url),
            &DatabaseFixture { seed },
            &mut RandomDatabaseName,
        )
        .expect("the configured Postgres server provisions a seeded database");
        Self {
            environment,
            database: Some(database),
            gateway: None,
            directory: TempDir::new().expect("a temporary folder for the gateway"),
            provider: free_port(),
        }
    }

    // Stops the running gateway, starts one on the seeded database and returns its origin once it answers.
    pub(crate) fn start(&mut self, spec: &ProxySpec<'_>) -> String {
        self.stop();
        let config = self.directory.path().join("config.yaml");
        fs::write(&config, spec.config).expect("the gateway config is written");
        let port = free_port();
        let log = self.directory.path().join(format!("betterlite-{port}.log"));
        let output = fs::File::create(&log).expect("the gateway log opens");
        let mut command = self.gateway_command(spec, &config, port);
        command
            .stdout(output.try_clone().expect("the log is shared"))
            .stderr(output);
        let child = command.spawn().expect("setpriv starts betterlite");
        let mut gateway = Gateway { child, log };
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        wait_ready(
            &mut gateway,
            address,
            &format!("{}/health/liveliness", spec.root_path),
        );
        self.gateway = Some(gateway);
        format!("http://{address}")
    }

    fn gateway_command(&self, spec: &ProxySpec<'_>, config: &Path, port: u16) -> Command {
        let database = self
            .database
            .as_ref()
            .expect("the database lives until drop");
        let mut command = Command::new("setpriv");
        command
            .args(["--pdeathsig", "KILL", "--"])
            .arg(&self.environment.binary)
            .arg("--config")
            .arg(config)
            .args(["--host", "127.0.0.1", "--port"])
            .arg(port.to_string());
        command
            .current_dir(self.directory.path())
            .process_group(0)
            .env("DATABASE_URL", database.options.url.expose_secret())
            .env("LITELLM_MASTER_KEY", MASTER_KEY)
            .env("UI_USERNAME", UI_USERNAME)
            .env("UI_PASSWORD", UI_PASSWORD)
            .env("SERVER_ROOT_PATH", spec.root_path)
            .env("LITELLM_LOCAL_MODEL_COST_MAP", "True")
            .env(
                "OPENAI_API_BASE",
                format!("http://127.0.0.1:{}/v1", self.provider),
            )
            .env("OPENAI_API_KEY", PROVIDER_KEY)
            .envs(spec.env.iter().copied());
        command
    }

    // Runs the named spec files under tools/dashboard/browser with Chromium against the gateway start returned.
    pub(crate) fn browse(&self, origin: &str, steps: &[&str], env: &[(&str, &str)]) {
        let gateway = self.gateway.as_ref().expect("start runs before browse");
        let browser = Path::new(env!("CARGO_MANIFEST_DIR")).join("../dashboard/browser");
        let artifacts = self.directory.path().join("browser");
        let mut command = Command::new("setpriv");
        command
            .args(["--pdeathsig", "KILL", "--", "node"])
            .arg(browser.join("node_modules/@playwright/test/cli.js"));
        command
            .args(["test", "--config"])
            .arg(browser.join("playwright.config.ts"))
            .args(steps);
        command
            .current_dir(browser)
            .process_group(0)
            .env("PLAYWRIGHT_BROWSERS_PATH", &self.environment.browsers);
        command
            .env("DASHBOARD_ORIGIN", origin)
            .env("DASHBOARD_ARTIFACTS", artifacts);
        command
            .env("DASHBOARD_UI_USERNAME", UI_USERNAME)
            .env("DASHBOARD_UI_PASSWORD", UI_PASSWORD)
            .env("DASHBOARD_PROVIDER_PORT", self.provider.to_string());
        command.envs(env.iter().copied());
        let mut child = command
            .spawn()
            .expect("setpriv starts node with Playwright");
        let status = wait_exit(&mut child, BROWSER_TIMEOUT);
        assert!(
            status.success(),
            "Playwright failed {steps:?} with {status}; gateway log:\n{}",
            tail(&gateway.log)
        );
    }

    fn stop(&mut self) {
        if let Some(mut gateway) = self.gateway.take() {
            kill_group(&mut gateway.child);
        }
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        self.stop();
        if let Some(database) = self.database.take() {
            let closed = database.close();
            // a second panic while a failed test unwinds would abort and hide the first one
            assert!(
                thread::panicking() || closed.is_ok(),
                "the seeded database was not dropped: {closed:?}"
            );
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port()
}

fn wait_ready(gateway: &mut Gateway, address: SocketAddr, path: &str) {
    let deadline = Instant::now()
        .checked_add(READY_TIMEOUT)
        .expect("the deadline fits");
    loop {
        if let Some(status) = gateway.child.try_wait().expect("the gateway status reads") {
            panic!(
                "betterlite exited with {status} before it answered:\n{}",
                tail(&gateway.log)
            );
        }
        if answers_ok(address, path) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "betterlite did not answer {path} in time:\n{}",
            tail(&gateway.log)
        );
        thread::park_timeout(POLL);
    }
}

fn answers_ok(address: SocketAddr, path: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(1)) else {
        return false;
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    let mut status = String::new();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .is_ok()
        && stream.write_all(request.as_bytes()).is_ok()
        && BufReader::new(stream).read_line(&mut status).is_ok()
        && status.split_whitespace().nth(1) == Some("200")
}

fn wait_exit(child: &mut Child, limit: Duration) -> ExitStatus {
    let deadline = Instant::now()
        .checked_add(limit)
        .expect("the deadline fits");
    loop {
        if let Some(status) = child.try_wait().expect("the child status reads") {
            return status;
        }
        if Instant::now() >= deadline {
            kill_group(child);
            panic!("the browser run passed its {limit:?} limit");
        }
        thread::park_timeout(POLL);
    }
}

// The child leads its own process group, so Chromium and any helper die with it.
fn kill_group(child: &mut Child) {
    if child.try_wait().is_ok_and(|status| status.is_some()) {
        return;
    }
    let group = format!("-{}", child.id());
    let killed = Command::new("kill").args(["-KILL", "--", &group]).status();
    let reaped = child.wait();
    assert!(
        thread::panicking() || (killed.as_ref().is_ok_and(ExitStatus::success) && reaped.is_ok()),
        "kill {group} failed: {killed:?}, {reaped:?}"
    );
}

fn tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let skipped = text.lines().count().saturating_sub(60);
    text.lines().skip(skipped).collect::<Vec<_>>().join("\n")
}
