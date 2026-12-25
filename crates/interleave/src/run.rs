//! `interleave run` and `interleave init` (phase 8, D-135 to D-138): the
//! whole tool in one command, from one settings file.
//!
//! `interleave run` reads `interleave.yaml`, then:
//!
//! 1. starts the record proxies and the app (pointed at the proxy);
//! 2. saves the start data, runs the record command, stops the app;
//! 3. analyzes the recording;
//! 4. starts the attack proxy and the app again, attacks every candidate
//!    from the start data, stops the app, and puts the start data back.
//!
//! Every file goes to one folder (`interleave-out/` by default), so the
//! steps can also be rerun one by one with `record`, `analyze` and `attack`.

use std::future::Future;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::analyze;
use crate::scenario::Scenario;
use crate::session::{self, BoxError};
use crate::snapshot::{Db, Snapshot, hide_password, query_key};
use crate::verdict::Report;
use crate::{AttackArgs, ProxyArgs, RecordArgs};

/// The `interleave.yaml` format version. Bump it when a field changes meaning.
pub const CONFIG_VERSION: u32 = 1;

/// `interleave.yaml` (D-135).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    /// The app's test database, as a URL, with a superuser login.
    pub database: String,
    pub app: AppConfig,
    /// A shell command that sends the requests to record, to `$INTERLEAVE_URL`.
    /// `None`: the person sends them by hand and presses Enter.
    #[serde(default)]
    pub record: Option<String>,
    /// SQL checks that must be true after any run (D-010).
    #[serde(default)]
    pub invariants: Vec<String>,
    /// Where the SQL proxy listens; the app connects here.
    #[serde(default = "default_proxy")]
    pub proxy: SocketAddr,
    /// Where the recorder listens; the record command sends requests here.
    #[serde(default = "default_recorder")]
    pub recorder: SocketAddr,
    /// The folder for every file a run writes.
    #[serde(default = "default_out")]
    pub out: PathBuf,
    /// Skip the test-database checks (D-143). Only for a throwaway test
    /// database that is remote or big.
    #[serde(default)]
    pub confirm_test_database: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// A shell command that starts the app in the foreground.
    pub command: String,
    /// Where the app listens for HTTP.
    pub address: SocketAddr,
    /// Seconds the app has to start accepting connections.
    #[serde(default = "default_wait")]
    pub wait_seconds: u64,
}

fn default_proxy() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 6432))
}

fn default_recorder() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8080))
}

fn default_out() -> PathBuf {
    PathBuf::from("interleave-out")
}

fn default_wait() -> u64 {
    60
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "{}: {e} (run `interleave init` to write one)",
                path.display()
            )
        })?;
        let mut config: Config =
            yaml_serde::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        config.database = expand_env(&config.database, |name| std::env::var(name).ok())
            .map_err(|e| format!("{}: database: {e}", path.display()))?;
        if config.version != CONFIG_VERSION {
            return Err(format!(
                "{}: version {} (this build reads {CONFIG_VERSION})",
                path.display(),
                config.version
            ));
        }
        Ok(config)
    }
}

/// Replace each `${NAME}` with that environment variable, so a password can
/// stay out of `interleave.yaml` (D-145). An unset variable is an error.
fn expand_env(text: &str, var: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| "a `${` has no closing `}`".to_string())?;
        let name = &after[..end];
        let value = var(name).ok_or_else(|| format!("environment variable {name} is not set"))?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// What InterLeave makes of the `database` URL (D-136).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Database {
    /// The real Postgres, where the proxy connects.
    pub upstream: SocketAddr,
    /// InterLeave's own login, straight to Postgres (saves, resets, lock checks).
    pub direct: String,
    /// The same URL with the proxy's address, for the app. `sslmode=disable`
    /// is added if no sslmode is given, because the proxy has no TLS.
    pub for_app: String,
}

/// Split `scheme://[user[:password]@]host[:port][/db][?options]`, and build
/// the two URLs. A scheme like `postgresql+psycopg` (SQLAlchemy) is kept for
/// the app and cut to `postgresql` for InterLeave's own login.
pub fn parse_database(url: &str, proxy: SocketAddr) -> Result<Database, String> {
    let bad = |why: &str| format!("database {:?}: {why}", hide_password(url));
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| bad("expected a URL like postgres://user@127.0.0.1:5432/db"))?;
    if !scheme.starts_with("postgres") {
        return Err(bad("the scheme must be postgres:// or postgresql://"));
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host_port)) => (Some(user), host_port),
        None => (None, authority),
    };
    if host_port.contains(',') {
        return Err(bad("name one host only"));
    }
    // The driver lets these options override the host in the URL. Then the
    // proxy, the test-database guard and InterLeave's own login could each
    // reach a different server (D-143).
    let options = tail.split_once('?').map(|(_, q)| q).unwrap_or("");
    if options
        .split('&')
        .map(|kv| query_key(kv.split('=').next().unwrap_or_default()))
        .any(|k| matches!(k.as_str(), "host" | "hostaddr" | "port"))
    {
        return Err(bad(
            "put the host and port in the URL itself, not in ?host=, ?hostaddr= or ?port=",
        ));
    }
    // `[::1]:5432` or `host:5432` or `host`.
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (
            host,
            port.parse::<u16>()
                .map_err(|_| bad("the port is not a number"))?,
        ),
        _ => (host_port, 5432),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() || host.starts_with('%') {
        return Err(bad(
            "name a TCP host: InterLeave cannot reach a Unix socket",
        ));
    }
    let addresses: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| bad(&format!("cannot resolve {host}: {e}")))?
        .collect();
    // `localhost` can name ::1 and 127.0.0.1, and Postgres may listen on
    // only one. The app's driver tries each; the proxy needs one, so take
    // the first that answers.
    let upstream = match addresses.as_slice() {
        [] => return Err(bad(&format!("{host} has no address"))),
        [one] => *one,
        many => *many
            .iter()
            .find(|a| std::net::TcpStream::connect_timeout(a, Duration::from_secs(1)).is_ok())
            .unwrap_or(&many[0]),
    };
    let login = user.map(|u| format!("{u}@")).unwrap_or_default();
    let mut for_app = format!("{scheme}://{login}{proxy}{tail}");
    if !tail.contains("sslmode=") {
        for_app += if tail.contains('?') { "&" } else { "?" };
        for_app += "sslmode=disable";
    }
    Ok(Database {
        upstream,
        // The resolved address, not the name: the proxy, the guard and
        // InterLeave's own login must all reach the same server (D-143).
        direct: format!("postgresql://{login}{upstream}{tail}"),
        for_app,
    })
}

/// A shell command in its own process group, so a stop reaches every
/// process it started (`npm start` starts node, which starts more).
struct Process {
    child: Child,
    name: &'static str,
    group: Option<u32>,
}

impl Process {
    fn spawn(name: &'static str, mut command: Command) -> Result<Process, String> {
        command.process_group(0).kill_on_drop(true);
        let child = command
            .spawn()
            .map_err(|e| format!("cannot start the {name}: {e}"))?;
        let group = child.id();
        Ok(Process { child, name, group })
    }

    /// Start `line` with `sh -c`, with `env` added, output to `log` (or
    /// this terminal if `None`).
    fn shell(
        name: &'static str,
        line: &str,
        env: &[(&str, String)],
        log: Option<&Path>,
    ) -> Result<Process, String> {
        let mut command = Command::new("sh");
        command.arg("-c").arg(line).stdin(Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
        if let Some(log) = log {
            let file = std::fs::File::create(log)
                .map_err(|e| format!("cannot create {}: {e}", log.display()))?;
            let copy = file
                .try_clone()
                .map_err(|e| format!("cannot create {}: {e}", log.display()))?;
            command.stdout(file).stderr(copy);
        }
        Process::spawn(name, command)
    }

    /// Send `signal` to the whole group. With the `kill` program, because
    /// sending a signal from Rust needs `unsafe` or a new crate (D-137).
    fn signal(&self, signal: &str) {
        if let Some(group) = self.group {
            let _ = std::process::Command::new("kill")
                .args([signal, "--", &format!("-{group}")])
                .stderr(Stdio::null())
                .status();
        }
    }

    /// Ask the group to stop (SIGTERM); after 10 s, force it (SIGKILL).
    async fn stop(mut self) {
        self.signal("-TERM");
        if tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .is_err()
        {
            eprintln!(
                "interleave: the {} did not stop in 10 s; killing it",
                self.name
            );
            self.signal("-KILL");
            let _ = self.child.wait().await;
        }
        // The leader is gone; children that ignored SIGTERM must go too.
        self.signal("-KILL");
        self.group = None;
    }
}

impl Drop for Process {
    /// An early return or a panic must not leave the app running.
    fn drop(&mut self) {
        self.signal("-KILL");
    }
}

/// Wait until the app accepts TCP connections. Fail at once if it exits.
async fn wait_for_app(
    app: &mut Process,
    address: SocketAddr,
    wait: Duration,
    log: &Path,
) -> Result<(), String> {
    let see_log = format!("see {}", log.display());
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if tokio::net::TcpStream::connect(address).await.is_ok() {
            return Ok(());
        }
        if let Ok(Some(status)) = app.child.try_wait() {
            return Err(format!(
                "the app exited ({status}) before it listened on {address}; {see_log}"
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the app did not listen on {address} within {} s; {see_log} (raise app.wait_seconds if it is slow)",
                wait.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A stop request (Ctrl-C or SIGTERM) that many steps can wait for.
#[derive(Clone)]
struct Stop(watch::Receiver<bool>);

impl Stop {
    fn new(signal: impl Future<Output = ()> + Send + 'static) -> Stop {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            signal.await;
            let _ = tx.send(true);
        });
        Stop(rx)
    }

    async fn wait(mut self) {
        // An error means the signal task is gone: it can never fire.
        if self.0.wait_for(|stopped| *stopped).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    fn stopped(&self) -> bool {
        *self.0.borrow()
    }
}

const STOPPED: &str = "stopped by a signal before the verdict";

/// Said when a run finds and undoes what a run that died left (D-144).
pub const RECOVERED: &str = "an earlier run stopped before it put the data back; \
                             the data it saved is back now";

/// The paths of one run, all in the `out` folder.
struct Files {
    trace: PathBuf,
    scenario: PathBuf,
    candidates: PathBuf,
    attack_trace: PathBuf,
    report_md: PathBuf,
    report_json: PathBuf,
    app_record_log: PathBuf,
    app_attack_log: PathBuf,
}

impl Files {
    fn new(out: &Path) -> Files {
        Files {
            trace: out.join("trace.jsonl"),
            scenario: out.join("scenario.yaml"),
            candidates: out.join("candidates.json"),
            attack_trace: out.join("attack-trace.jsonl"),
            report_md: out.join("report.md"),
            report_json: out.join("report.json"),
            app_record_log: out.join("app-record.log"),
            app_attack_log: out.join("app-attack.log"),
        }
    }
}

/// Fixed settings for a run; the flags of `record` and `attack` keep them.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const RESET_TIMEOUT: Duration = Duration::from_secs(10);
const HOLD_TIMEOUT: Duration = Duration::from_secs(3);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// Nothing may answer at the app's address before InterLeave starts the
/// app: an app left running by a killed run would answer instead of the new
/// one, and the run would test the wrong process.
async fn address_free(address: SocketAddr) -> Result<(), String> {
    match tokio::net::TcpStream::connect(address).await {
        Ok(_) => Err(format!(
            "something already answers at app.address {address}, before InterLeave started \
             your app. Stop it (an app left from an earlier run?) and run again"
        )),
        Err(_) => Ok(()),
    }
}

/// The recording holds request bodies, login tokens and test data, so a
/// `.gitignore` of `*` keeps the out folder out of git (D-145). An existing
/// `.gitignore` is left alone, and so is a folder that is the current one.
fn ignore_in_git(out: &Path) -> Result<(), String> {
    let file = out.join(".gitignore");
    let here = std::env::current_dir().and_then(|d| d.canonicalize()).ok();
    if file.exists() || out.canonicalize().ok() == here {
        return Ok(());
    }
    std::fs::write(&file, "*\n").map_err(|e| format!("cannot write {}: {e}", file.display()))
}

/// `interleave run`. Returns the report; the caller prints it and picks the
/// exit code.
pub async fn run(
    config_path: &Path,
    signal: impl Future<Output = ()> + Send + 'static,
) -> Result<Report, BoxError> {
    let config = Config::load(config_path)?;
    let database = parse_database(&config.database, config.proxy)?;
    std::fs::create_dir_all(&config.out)
        .map_err(|e| format!("cannot create {}: {e}", config.out.display()))?;
    ignore_in_git(&config.out)?;
    let files = Files::new(&config.out);
    let stop = Stop::new(signal);
    // Fail early on a bad login, before the app starts.
    let db = Db::connect(&database.direct).await?;
    crate::safety::check(
        &db,
        &database.direct,
        database.upstream,
        config.confirm_test_database,
    )
    .await?;
    db.claim().await?;
    if Snapshot::recover(&db).await? {
        eprintln!("interleave: {RECOVERED}");
    }
    let app_env = vec![
        ("DATABASE_URL", database.for_app.clone()),
        ("INTERLEAVE_DATABASE_URL", database.for_app.clone()),
        ("PGHOST", config.proxy.ip().to_string()),
        ("PGPORT", config.proxy.port().to_string()),
        ("PGSSLMODE", "disable".to_string()),
    ];
    let wait = Duration::from_secs(config.app.wait_seconds.max(1));

    eprintln!(
        "interleave: [1/3] record. Requests are replayed many times: the app must use test \
         keys for email, SMS and payments, never live ones"
    );
    let record_args = RecordArgs {
        sql: ProxyArgs {
            listen: config.proxy,
            upstream: database.upstream,
            trace: files.trace.clone(),
            startup_timeout: STARTUP_TIMEOUT,
        },
        http_listen: config.recorder,
        app: config.app.address,
        max_body: 1024 * 1024,
        scenario: files.scenario.clone(),
    };
    let mut saved: Option<Snapshot> = None;
    let mut step: Result<(), String> = Ok(());
    let recorded = session::record(record_args, async {
        step = record_step(&config, &db, &app_env, &files, wait, &stop, &mut saved).await;
    })
    .await;
    // From here on, the start data is ours to put back on every path.
    let Some(snapshot) = saved else {
        step?;
        recorded?;
        return Err("the start data was not saved".into());
    };
    let result: Result<Report, BoxError> = async {
        step?;
        let recorded = recorded?;
        if recorded.recorded.requests == 0 {
            return Err(format!(
                "no requests were recorded. The record command must send its requests to \
                 $INTERLEAVE_URL (http://{}), not to the app",
                config.recorder
            )
            .into());
        }
        if recorded.written.lines == recorded.written.untagged {
            // A pass here would be false: the requests ran, but no SQL of
            // theirs came through the proxy.
            return Err(
                "the app sent no SQL through InterLeave while it served the requests. \
                 Does it read DATABASE_URL? If it reads another variable, map it in \
                 app.command, for example: command: DB_URL=$INTERLEAVE_DATABASE_URL npm start"
                    .into(),
            );
        }
        eprintln!("interleave: [2/3] analyze");
        let found = analyze::analyze_files(&files.trace, &files.scenario, &files.candidates)?;
        eprint!("{}", analyze::summary(&found));
        // The invariants live in interleave.yaml, so a new recording keeps them.
        let mut scenario = Scenario::load(&files.scenario)?;
        scenario.invariants = config.invariants.clone();
        scenario.save(&files.scenario).await?;
        if found.candidates.is_empty() {
            let report = Report::new(Vec::new());
            session::write_reports(&report, &files.report_md, &files.report_json)?;
            return Ok(report);
        }
        if stop.stopped() {
            return Err(STOPPED.into());
        }
        eprintln!("interleave: [3/3] attack");
        let attack_args = AttackArgs {
            listen: config.proxy,
            upstream: database.upstream,
            trace: files.attack_trace.clone(),
            startup_timeout: STARTUP_TIMEOUT,
            app: config.app.address,
            candidates: files.candidates.clone(),
            scenario: files.scenario.clone(),
            only: None,
            spread_ms: 0,
            hold_timeout: HOLD_TIMEOUT,
            db: database.direct.clone(),
            confirm_test_database: config.confirm_test_database,
            reset_timeout: RESET_TIMEOUT,
            report_md: files.report_md.clone(),
            report_json: files.report_json.clone(),
            lock_poll_ms: 10,
            app_wait: wait,
            answer_timeout: ANSWER_TIMEOUT,
        };
        // The app must not see the used-up data while it starts (it may cache it).
        snapshot.restore(&db).await?;
        let mut app: Option<Process> = None;
        // Started once the attack proxy listens; an app that exits while it
        // starts fails the run at once, as in the record step.
        let app_ready = async {
            address_free(config.app.address).await?;
            let started = app.insert(Process::shell(
                "app",
                &config.app.command,
                &app_env,
                Some(&files.app_attack_log),
            )?);
            wait_for_app(started, config.app.address, wait, &files.app_attack_log).await
        };
        let report = session::attack(
            attack_args,
            Some((&db, &snapshot)),
            app_ready,
            stop.clone().wait(),
        )
        .await;
        if let Some(app) = app {
            app.stop().await;
        }
        report.map_err(|e| {
            format!(
                "{e} (the app's output is in {})",
                files.app_attack_log.display()
            )
            .into()
        })
    }
    .await;
    // Put the start data back, and drop the saved copy, whatever happened.
    let put_back = session::put_back(&db, &snapshot).await;
    let report = result?;
    put_back?;
    Ok(report)
}

/// The record step, run while the record proxies listen: start the app,
/// save the start data into `saved`, send the requests, stop the app.
async fn record_step(
    config: &Config,
    db: &Db,
    app_env: &[(&str, String)],
    files: &Files,
    wait: Duration,
    stop: &Stop,
    saved: &mut Option<Snapshot>,
) -> Result<(), String> {
    address_free(config.app.address).await?;
    let mut app = Process::shell(
        "app",
        &config.app.command,
        app_env,
        Some(&files.app_record_log),
    )?;
    let result = async {
        tokio::select! {
            r = wait_for_app(&mut app, config.app.address, wait, &files.app_record_log) => r?,
            () = stop.clone().wait() => return Err(STOPPED.to_string()),
        }
        // After the app is up: an app may write at start (migrations, seeds).
        *saved = Some(Snapshot::take(db, RESET_TIMEOUT).await?);
        let url = format!("http://{}", config.recorder);
        match &config.record {
            Some(line) => {
                eprintln!("interleave: running the record command: {line}");
                let env = [("INTERLEAVE_URL", url)];
                let mut driver = Process::shell("record command", line, &env, None)?;
                let status = tokio::select! {
                    status = driver.child.wait() => status.map_err(|e| e.to_string())?,
                    () = stop.clone().wait() => {
                        driver.stop().await;
                        return Err(STOPPED.to_string());
                    }
                };
                if !status.success() {
                    // Its requests were still recorded; a failed test does not spoil them.
                    eprintln!(
                        "interleave: the record command ended with {status}; going on with \
                         what it recorded"
                    );
                }
            }
            None => {
                eprintln!(
                    "interleave: send the requests to record to {url} (not to the app), \
                     then press Enter"
                );
                let mut line = String::new();
                let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
                tokio::select! {
                    r = tokio::io::AsyncBufReadExt::read_line(&mut stdin, &mut line) => {
                        r.map_err(|e| e.to_string())?;
                    }
                    () = stop.clone().wait() => return Err(STOPPED.to_string()),
                }
            }
        }
        Ok(())
    }
    .await;
    app.stop().await;
    result
}

/// `interleave init` on a file that exists: check each setting and say in
/// plain words what to fix, without changing anything (D-146).
async fn check(path: &Path) -> Result<(), String> {
    eprintln!(
        "interleave: {} exists; checking it (nothing is changed)",
        path.display()
    );
    let mut problems = 0;
    let mut say = |ok: bool, text: String| {
        eprintln!("  {} {text}", if ok { "ok " } else { "FIX" });
        if !ok {
            problems += 1;
        }
    };
    let config = match Config::load(path) {
        Ok(config) => config,
        Err(e) => {
            say(false, e);
            return Err("fix the settings file, then run `interleave init` again".into());
        }
    };
    say(true, "the settings file reads".into());
    match parse_database(&config.database, config.proxy) {
        Err(e) => say(false, e),
        Ok(database) => {
            let connect =
                tokio::time::timeout(Duration::from_secs(10), Db::connect(&database.direct));
            match connect.await {
                Err(_) => say(
                    false,
                    format!(
                        "no answer from the database at {} in 10 s; is Postgres running?",
                        database.upstream
                    ),
                ),
                Ok(Err(e)) => say(
                    false,
                    format!(
                        "{e}. Is Postgres running, and are the host, port, user, password and database name right?"
                    ),
                ),
                Ok(Ok(db)) => {
                    say(
                        true,
                        format!("logged in to the database at {}", database.upstream),
                    );
                    match db.is_superuser().await {
                        Ok(true) => say(true, "the login is a superuser".into()),
                        Ok(false) => say(false, "the login is not a superuser; InterLeave needs one to reset the data (use the postgres login of your test database)".into()),
                        Err(e) => say(false, e),
                    }
                    match crate::safety::check(
                        &db,
                        &database.direct,
                        database.upstream,
                        config.confirm_test_database,
                    )
                    .await
                    {
                        Ok(()) => say(true, "it looks like a test database".into()),
                        Err(e) => say(false, e),
                    }
                }
            }
        }
    }
    let program = config
        .app
        .command
        .split_whitespace()
        .find(|word| !word.contains('='))
        .unwrap_or("");
    let found = Command::new("sh")
        .arg("-c")
        .arg("command -v \"$1\"")
        .arg("sh")
        .arg(program)
        .stdout(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());
    if found {
        say(true, format!("the app command {program:?} is found"));
    } else {
        say(
            false,
            format!(
                "the app command {program:?} is not found; run `interleave` in your app's folder, or fix app.command"
            ),
        );
    }
    for (what, addr) in [
        ("app.address", config.app.address),
        ("proxy", config.proxy),
        ("recorder", config.recorder),
    ] {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            say(
                false,
                format!(
                    "{what} {addr} is already in use; stop what runs there (InterLeave starts your app itself) or pick another port"
                ),
            );
        } else {
            say(true, format!("{what} {addr} is free"));
        }
    }
    match &config.record {
        Some(_) => say(true, "a record command is set".into()),
        None => {
            eprintln!("  --  no record command: you send the requests by hand, then press Enter")
        }
    }
    if problems == 0 {
        eprintln!("interleave: all good; run `interleave run`");
        Ok(())
    } else {
        Err(format!(
            "{problems} thing(s) to fix, then run `interleave init` again"
        ))
    }
}

/// `interleave init`: write a commented `interleave.yaml` to fill in (D-138).
/// Guesses from the folder and from `$DATABASE_URL`; never replaces a file.
/// On a file that exists, it checks the settings instead (D-146).
pub async fn init(path: &Path) -> Result<(), String> {
    if path.exists() {
        return check(path).await;
    }
    // A set $DATABASE_URL is named, not copied, so its password stays out of
    // the file (D-145).
    let database = match std::env::var("DATABASE_URL") {
        Ok(url) if parse_database(&url, default_proxy()).is_ok() => "${DATABASE_URL}".to_string(),
        _ => "postgres://postgres@127.0.0.1:5432/myapp_test".to_string(),
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (command, address) = if dir.join("package.json").exists() {
        ("npm start", "127.0.0.1:3000")
    } else if dir.join("manage.py").exists() {
        (
            "python manage.py runserver 127.0.0.1:8000 --noreload",
            "127.0.0.1:8000",
        )
    } else if dir.join("Gemfile").exists() {
        ("bin/rails server -p 3000", "127.0.0.1:3000")
    } else {
        ("./start-app.sh", "127.0.0.1:8000")
    };
    let text = format!(
        "# InterLeave settings. Run `interleave run` in this folder.
# Use a TEST database only: InterLeave changes its data on purpose.
version: 1

# Your app's test database, with a superuser login. InterLeave saves its data
# before the run, resets it between tries, and puts it back at the end.
# ${{NAME}} is read from the environment, so a password can stay out of this
# file. InterLeave stops if the database is not on this computer or a private
# network, or is big (over 1 GB, or a table over 100,000 rows). If it really
# is a throwaway test copy, add: confirm_test_database: true
database: {database}

app:
  # How to start your app in the foreground. Replayed requests run many
  # times, so give the app TEST keys for email, SMS and payments, never live
  # ones. InterLeave starts it with
  # DATABASE_URL (and INTERLEAVE_DATABASE_URL, PGHOST, PGPORT) pointed at
  # InterLeave's proxy. If your app reads another variable, map it:
  #   command: DB_URL=$INTERLEAVE_DATABASE_URL npm start
  command: {command}
  # Where your app listens for HTTP.
  address: {address}
  # Seconds your app may take to start.
  wait_seconds: 60

# A command that sends the requests to test (your API tests, a script, curl).
# It must send them to $INTERLEAVE_URL, not to the app. Leave it out to send
# them by hand; InterLeave then waits until you press Enter.
# record: pytest tests/api --base-url $INTERLEAVE_URL

# SQL checks that must be true after any run (optional). Each one returns one
# boolean. A check that holds one request after the other but fails when two
# requests run together is proof of a race bug.
invariants: []
#  - SELECT count(*) <= 1 FROM redemptions WHERE code = 'SAVE10'
"
    );
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    eprintln!(
        "interleave: wrote {}; fill in database, app and record, then run `interleave init` \
         again to check them",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy() -> SocketAddr {
        "127.0.0.1:6432".parse().unwrap()
    }

    #[test]
    fn a_database_url_gives_the_upstream_and_both_urls() {
        let db = parse_database("postgres://shop:secret@127.0.0.1:5433/shop_test", proxy())
            .expect("valid");
        assert_eq!(db.upstream, "127.0.0.1:5433".parse().unwrap());
        assert_eq!(
            db.direct,
            "postgresql://shop:secret@127.0.0.1:5433/shop_test"
        );
        assert_eq!(
            db.for_app,
            "postgres://shop:secret@127.0.0.1:6432/shop_test?sslmode=disable"
        );
    }

    #[test]
    fn options_and_driver_schemes_are_kept_for_the_app() {
        let db = parse_database(
            "postgresql+psycopg://u@localhost/db?application_name=x",
            proxy(),
        )
        .expect("valid");
        assert_eq!(db.upstream.port(), 5432);
        assert!(db.upstream.ip().is_loopback());
        assert_eq!(
            db.direct,
            format!("postgresql://u@{}/db?application_name=x", db.upstream)
        );
        assert_eq!(
            db.for_app,
            "postgresql+psycopg://u@127.0.0.1:6432/db?application_name=x&sslmode=disable"
        );
        // A given sslmode is the user's choice.
        let db =
            parse_database("postgres://u@[::1]:5432/db?sslmode=disable", proxy()).expect("valid");
        assert_eq!(db.upstream, "[::1]:5432".parse().unwrap());
        assert_eq!(db.for_app, "postgres://u@127.0.0.1:6432/db?sslmode=disable");
        // A password with an @ in it: the last @ ends the login.
        let db = parse_database("postgres://u:p@ss@127.0.0.1/db", proxy()).expect("valid");
        assert_eq!(
            db.for_app,
            "postgres://u:p@ss@127.0.0.1:6432/db?sslmode=disable"
        );
    }

    #[test]
    fn env_variables_in_the_database_are_filled_in() {
        let var = |name: &str| (name == "PW").then(|| "s3cret".to_string());
        assert_eq!(
            expand_env("postgres://u:${PW}@127.0.0.1/db", var).unwrap(),
            "postgres://u:s3cret@127.0.0.1/db"
        );
        assert_eq!(expand_env("no vars", var).unwrap(), "no vars");
        assert!(
            expand_env("${NOPE}", var)
                .unwrap_err()
                .contains("NOPE is not set")
        );
        assert!(expand_env("${PW", var).is_err());
    }

    #[test]
    fn a_bad_database_url_is_an_error_that_says_why() {
        for (url, why) in [
            ("host=127.0.0.1 dbname=x", "expected a URL"),
            ("mysql://u@127.0.0.1/db", "scheme"),
            ("postgres://u@127.0.0.1:abc/db", "port"),
            ("postgres://u@h1:5432,h2:5432/db", "one host"),
            ("postgres:///db", "TCP host"),
            ("postgres:///db?host=/tmp", "?host="),
            ("postgres://u@127.0.0.1/db?hostaddr=52.1.2.3", "?hostaddr="),
            (
                "postgres://u@127.0.0.1/db?%68ostaddr=10.0.0.5",
                "?hostaddr=",
            ),
        ] {
            let err = parse_database(url, proxy()).unwrap_err();
            assert!(err.contains(why), "{url}: {err}");
        }
        // A bad URL's error never shows its password.
        let err = parse_database("postgres://u:s3cret@127.0.0.1:abc/db", proxy()).unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");
    }

    #[test]
    fn the_config_reads_with_defaults_and_rejects_typos() {
        let dir = std::env::temp_dir().join(format!(
            "interleave-config-{}-{}",
            std::process::id(),
            crate::trace::now_us()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("interleave.yaml");
        std::fs::write(
            &path,
            "version: 1\ndatabase: postgres://u@127.0.0.1/db\napp:\n  command: ./app\n  address: 127.0.0.1:8000\n",
        )
        .unwrap();
        let config = Config::load(&path).expect("load");
        assert_eq!(config.proxy, default_proxy());
        assert_eq!(config.recorder, default_recorder());
        assert_eq!(config.out, PathBuf::from("interleave-out"));
        assert_eq!(config.app.wait_seconds, 60);
        assert_eq!(config.record, None);
        // A misspelled key is an error, not a silent default.
        std::fs::write(
            &path,
            "version: 1\ndatabase: x\napp:\n  command: ./app\n  adress: 127.0.0.1:8000\n",
        )
        .unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.contains("adress"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn init_writes_a_file_that_loads_and_then_checks_it() {
        let dir = std::env::temp_dir().join(format!(
            "interleave-init-{}-{}",
            std::process::id(),
            crate::trace::now_us()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let path = dir.join("interleave.yaml");
        init(&path).await.expect("init");
        let written = std::fs::read_to_string(&path).unwrap();
        let config = Config::load(&path).expect("the template loads as it is");
        assert_eq!(config.app.command, "npm start");
        assert!(!written.is_empty());
        // The second time it checks the file and changes nothing. A port
        // that is not a number always needs fixing, whatever $DATABASE_URL is.
        let fixture: String = written
            .lines()
            .map(|line| {
                if line.starts_with("database:") {
                    "database: postgres://postgres@127.0.0.1:invalid/nope\n".to_string()
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        assert!(fixture.contains("127.0.0.1:invalid/nope"));
        std::fs::write(&path, &fixture).unwrap();
        let err = init(&path).await.unwrap_err();
        assert!(err.contains("to fix"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), fixture);
        std::fs::remove_dir_all(&dir).ok();
    }
}
