//! Starting a tile's app and stopping it again.
//!
//! An ordinary app runs in its own systemd scope, which holds every process it starts
//! (Brave's renderers, a wrapper's children), so stopping the scope closes the whole
//! app. A Flatpak app is started directly instead, because Flatpak moves it into a
//! scope of its own; the launcher records that instance (its process id and start
//! time) in a runtime file, and closes exactly that instance, never others of the same
//! app, also after a launcher crash.

use crate::config::Action;
use anyhow::{bail, Context};
use gio::prelude::*;
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Matches the scope of every app any launcher instance started.
const ALL_SCOPES: &str = "vextheater-app-*.scope";
/// How long an app gets after its SIGTERM before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long killed apps get to disappear, and the limit on each helper command.
const KILL_GRACE: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(200);
/// `flatpak kill` is tried this many times on one app before the launcher gives up on it.
const MAX_KILL_ATTEMPTS: u32 = 2;
/// How long [`check_early_exit`] waits for an app to show up in `flatpak ps`.
const EARLY_EXIT_WATCH: Duration = Duration::from_secs(3);

/// The timings, helper programs and record file the lifecycle uses. The default is the
/// real set; the tests give it millisecond timings and stub programs, so the whole
/// start and close lifecycle runs against real processes without Flatpak or systemd.
#[derive(Clone)]
struct Env {
    stop_timeout: Duration,
    kill_grace: Duration,
    poll: Duration,
    flatpak: String,
    systemctl: String,
    systemd_run: String,
    /// Where the running Flatpak instances are recorded.
    records: PathBuf,
}

impl Default for Env {
    fn default() -> Self {
        Env {
            stop_timeout: STOP_TIMEOUT,
            kill_grace: KILL_GRACE,
            poll: POLL,
            flatpak: "flatpak".into(),
            systemctl: "systemctl".into(),
            systemd_run: "systemd-run".into(),
            records: flatpaks_file(),
        }
    }
}

/// An app started from a tile.
pub struct Running {
    /// Identifies this launch, e.g. in its exit callback.
    pub id: String,
    /// The scope an ordinary app runs in.
    scope: Option<String>,
    /// The instance record of a Flatpak app.
    flatpak: Option<FlatpakApp>,
    pub process: gio::Subprocess,
    pub started: Instant,
}

impl Running {
    /// The record of a Flatpak app, for [`check_early_exit`].
    pub fn flatpak_app(&self) -> Option<FlatpakApp> {
        self.flatpak.clone()
    }
}

/// A Flatpak app the launcher started, identified by its first process: the launched
/// `sh`, exec'd into `flatpak run` and then into Flatpak's wrapper (bwrap), so one
/// process id from launch to exit. The start time tells it apart from a later process
/// that reuses the id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlatpakApp {
    app: String,
    pid: u32,
    start_time: u64,
    /// Its one SIGTERM has been sent. A later close only waits and kills, never sends
    /// a second, which would kill a Chromium-based app that is shutting down cleanly.
    #[serde(default)]
    termed: bool,
    /// How many times `flatpak kill` has failed to remove it.
    #[serde(default)]
    kill_attempts: u32,
}

thread_local! {
    static NEXT_LAUNCH: Cell<u32> = const { Cell::new(0) };
}

/// Starts the app behind a `command`, `desktop` or `flatpak` action.
pub fn start(action: &Action) -> anyhow::Result<Running> {
    start_with(action, &Env::default())
}

fn start_with(action: &Action, env: &Env) -> anyhow::Result<Running> {
    match action {
        Action::Command(command) => start_in_scope(command, env),
        Action::Flatpak(id) => start_flatpak(
            id,
            &format!("exec {} run {}", shell_quote(&env.flatpak), shell_quote(id)),
            env,
        ),
        Action::Desktop(id) => {
            let info = gio_unix::DesktopAppInfo::new(id)
                .with_context(|| format!("no installed application has the id {id}"))?;
            let exec = info
                .commandline()
                .with_context(|| format!("{id} has no Exec line"))?;
            let command = desktop_command(&exec.to_string_lossy(), &EntryFields::of(&info))?;
            match info.string("X-Flatpak") {
                Some(app) => start_flatpak(&app, &command, env),
                None => start_in_scope(&command, env),
            }
        }
        Action::Submenu(_) | Action::Builtin(_) => bail!("not an app: {action:?}"),
    }
}

/// Whether the app behind `action` is installed, as far as the launcher can tell. Only a
/// `desktop` or a `flatpak` action can be found not to be; anything else, a `command`
/// included, is taken as runnable.
pub fn is_installed(action: &Action) -> bool {
    match action {
        Action::Desktop(id) => gio_unix::DesktopAppInfo::new(id).is_some(),
        Action::Flatpak(id) => flatpak_installed(id, &flatpak_app_dirs()),
        _ => true,
    }
}

/// Where Flatpak keeps an installed app: one directory per application id.
fn flatpak_app_dirs() -> [PathBuf; 2] {
    [
        PathBuf::from("/var/lib/flatpak/app"),
        glib::user_data_dir().join("flatpak/app"),
    ]
}

/// A Flatpak is installed if its exported desktop file is in the data directories, or
/// it has a directory in one of `app_dirs`. The second covers a service whose
/// `XDG_DATA_DIRS` lacks Flatpak's export directories, which would otherwise mark an
/// installed app missing.
fn flatpak_installed(id: &str, app_dirs: &[PathBuf]) -> bool {
    if id.is_empty() || id.contains('/') {
        return false;
    }
    gio_unix::DesktopAppInfo::new(&format!("{id}.desktop")).is_some()
        || app_dirs.iter().any(|dir| dir.join(id).is_dir())
}

fn next_id() -> String {
    let n = NEXT_LAUNCH.with(|next| next.replace(next.get() + 1));
    format!("vextheater-app-{}-{n}", std::process::id())
}

fn start_in_scope(command: &str, env: &Env) -> anyhow::Result<Running> {
    let id = next_id();
    let argv = scope_argv(&env.systemd_run, &id, command);
    let argv: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
    let process = gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE)
        .with_context(|| format!("cannot start {command}"))?;
    Ok(Running {
        scope: Some(format!("{id}.scope")),
        id,
        flatpak: None,
        process,
        started: Instant::now(),
    })
}

fn start_flatpak(app: &str, command: &str, env: &Env) -> anyhow::Result<Running> {
    let argv = [OsStr::new("sh"), OsStr::new("-c"), OsStr::new(command)];
    let process = gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE)
        .with_context(|| format!("cannot start {command}"))?;

    // Read while the process cannot have exited unnoticed: it is ours and unreaped.
    let record = process
        .identifier()
        .and_then(|pid| pid.parse().ok())
        .and_then(|pid| {
            proc_stat(pid).map(|stat| FlatpakApp {
                app: app.to_owned(),
                pid,
                start_time: stat.start_time,
                termed: false,
                kill_attempts: 0,
            })
        });
    match &record {
        Some(record) => {
            let mut apps = load_flatpaks(&env.records);
            apps.push(record.clone());
            save_flatpaks(&env.records, &apps);
        }
        // Practically unreachable: the child was just spawned and is not reaped until
        // the main loop runs, so /proc/<pid>/stat exists (at worst as a zombie). If it
        // does fail, say so loudly; closing then falls back to the launched process.
        None => log::error!(
            "cannot identify the {app} process; closing it signals the launched process only"
        ),
    }

    Ok(Running {
        id: next_id(),
        scope: None,
        flatpak: record,
        process,
        started: Instant::now(),
    })
}

/// Why the previous app could not be confirmed closed.
pub enum StopError {
    /// Still running at the time limit; the next app starts anyway.
    Timeout,
    /// These Flatpak apps would not close even after repeated `flatpak kill`s, and are
    /// no longer tracked; the next app starts anyway.
    GaveUp {
        apps: Vec<String>,
        /// Something else was still running at the time limit too, as with `Timeout`.
        others_still_running: bool,
    },
    /// The scopes could not be listed, so whether an app is still running is unknown.
    /// The next app is not started, rather than risk starting it over a live one. The
    /// launched app is handed back untouched, for the next close to retry with.
    Unknown(Option<Running>),
}

/// Closes every app started from a tile, by this launcher or by one that crashed, and
/// returns once they are gone. Starting the next app only then means it cannot hand
/// its window to the closing one, as a second Brave would to a Brave that is still
/// shutting down. The caller runs one of these at a time.
///
/// `launched` is the app this launcher started last. It is tracked through its own
/// process too, since a close can begin before systemd or Flatpak know about it.
///
/// Every process gets at most one SIGTERM: Chromium-based apps such as Brave start a
/// clean shutdown on the first and die on a second, losing their session. A Flatpak
/// app that outlives its close stays recorded with `termed` set, so a later close only
/// waits for it and uses `flatpak kill`; and after [`MAX_KILL_ATTEMPTS`] failed kills
/// the launcher gives up on it, with a toast, instead of costing every close the wait.
///
/// The scopes, the launched app and each recorded Flatpak instance are closed side by
/// side.
///
/// The worst case is about 20 s: up to 2 s to list the scopes, then the slowest of
/// - the scopes: 5 s to stop, 2 s to re-list after a failed stop, 2 s to SIGKILL and
///   2 s for the last listing in that grace: 11 s;
/// - a launched app whose scope registered during the close: 5 s for it to exit, 2 s
///   to SIGKILL it, then the same 11 s for its scope: 18 s;
/// - a Flatpak instance: 5 s to find it, 5 s for it to exit after its SIGTERM, then
///   `flatpak kill` and its effect share 2 s: 12 s. Signals are system calls and take
///   no time.
pub async fn stop_all(launched: Option<Running>) -> Result<(), StopError> {
    stop_all_with(launched, Rc::new(Env::default())).await
}

async fn stop_all_with(launched: Option<Running>, env: Rc<Env>) -> Result<(), StopError> {
    // The launcher starts nothing while a close is running, so these are all the apps
    // there are, apart from a launched app that has not registered yet.
    let Some(scopes) = running_scopes(&env).await else {
        log::error!("cannot list the app scopes; not starting anything over them");
        return Err(StopError::Unknown(launched));
    };

    // Chromium-based apps (Brave) move their main process into a scope of their own,
    // `app-org.chromium.Chromium-<pid>.scope`, out of the one the launcher made, which is
    // then left holding only the wrapper script. They are found now, by their ancestry,
    // while it can still be followed: once the wrapper is stopped they are orphans.
    let mut scopes = scopes;
    scopes.extend(escaped_scopes(&scopes, &snapshot_processes()));

    let mut flatpaks = load_flatpaks(&env.records);
    if let Some(record) = launched.as_ref().and_then(|l| l.flatpak.clone()) {
        if !flatpaks.iter().any(|saved| saved.same_process(&record)) {
            flatpaks.push(record);
        }
    }

    let context = glib::MainContext::ref_thread_default();
    let flatpak_tasks: Vec<_> = flatpaks
        .into_iter()
        .map(|record| {
            let task = context.spawn_local(stop_flatpak(record.clone(), env.clone()));
            (record, task)
        })
        .collect();
    // A Flatpak launch is closed through its record; any other app through its scope
    // and process, or through its process alone should it have no scope.
    let launched_task = launched
        .filter(|launched| launched.flatpak.is_none())
        .map(|launched| {
            let scope = launched.scope.clone();
            let registered = scope.as_ref().is_some_and(|scope| scopes.contains(scope));
            let env = env.clone();
            context.spawn_local(async move {
                stop_process(&launched, scope.as_deref(), registered, &env).await
            })
        });

    let mut closed = stop_scopes(&scopes, &env).await;
    if let Some(task) = launched_task {
        closed &= task.await.unwrap_or(false);
    }
    let mut still_running = Vec::new();
    let mut gave_up = Vec::new();
    for (original, task) in flatpak_tasks {
        match task.await {
            Ok((_, FlatpakOutcome::Closed)) => {}
            Ok((record, FlatpakOutcome::Stuck)) => still_running.push(record),
            Ok((record, FlatpakOutcome::GaveUp)) => gave_up.push(record.app),
            // A task that did not finish may have SIGTERMed the app: what it recorded
            // beforehand, not the record it started with, is what stays.
            Err(_) => {
                let durable = load_flatpaks(&env.records)
                    .into_iter()
                    .find(|saved| saved.same_process(&original));
                still_running.push(durable.unwrap_or(original));
            }
        }
    }
    save_flatpaks(&env.records, &still_running);

    let others_still_running = !(closed && still_running.is_empty());
    if !gave_up.is_empty() {
        Err(StopError::GaveUp {
            apps: gave_up,
            others_still_running,
        })
    } else if others_still_running {
        Err(StopError::Timeout)
    } else {
        Ok(())
    }
}

/// Waits for a launched app's process to exit, killing it at the time limit. If it has
/// a scope and that was registered, the scope is being stopped with the others, which
/// sends the SIGTERM. Otherwise the app gets its SIGTERM here, and its scope, should it
/// have registered meanwhile, is stopped once that process is gone, with the same budget
/// and check as the others, so nothing in it is signalled twice.
async fn stop_process(
    launched: &Running,
    scope: Option<&str>,
    registered: bool,
    env: &Env,
) -> bool {
    if scope.is_none() || !registered {
        launched.process.send_signal(libc::SIGTERM);
    }
    let mut exited = glib::future_with_timeout(env.stop_timeout, launched.process.wait_future())
        .await
        .is_ok();
    if !exited {
        log::warn!(
            "{} still running after {:?}; killing it",
            launched.id,
            env.stop_timeout
        );
        launched.process.force_exit();
        exited = glib::future_with_timeout(env.kill_grace, launched.process.wait_future())
            .await
            .is_ok();
    }
    match scope {
        Some(scope) if exited && !registered => stop_scopes(&[scope.to_owned()], env).await,
        _ => exited,
    }
}

/// How closing one recorded Flatpak instance ended.
enum FlatpakOutcome {
    Closed,
    /// Still running; stays recorded for a later close to try again.
    Stuck,
    /// Still running after [`MAX_KILL_ATTEMPTS`] failed kills; no longer tracked.
    GaveUp,
}

/// Closes one recorded Flatpak instance: one SIGTERM, ever, to the app inside the
/// sandbox so it can shut down cleanly, and `flatpak kill` on that instance if it is
/// still there afterwards.
///
/// Nothing is signalled until the instance is listed with its sandbox info (`child-pid`
/// not 0), which can take a moment after the launch: signalling the launcher-side
/// process earlier takes the sandbox down with it, so the app never shuts down cleanly.
/// If that has not happened after the stop timeout (`flatpak ps` failing, the instance
/// never listed or never ready), the recorded process gets the one SIGTERM instead, and
/// a SIGKILL after another timeout. The record is returned with what was done to it.
async fn stop_flatpak(mut record: FlatpakApp, env: Rc<Env>) -> (FlatpakApp, FlatpakOutcome) {
    let deadline = Instant::now() + env.stop_timeout;
    let ready = loop {
        if !record.alive() {
            return (record, FlatpakOutcome::Closed);
        }
        let listed = flatpak_instances(&env, deadline).await;
        let answered = listed.is_some();
        let ours = listed.and_then(|all| all.into_iter().find(|i| record.owns(i)));
        if let Some(targets) = ours.as_ref().and_then(Instance::term_targets) {
            break ours.map(|instance| (instance, targets));
        }
        // A record an earlier close already SIGTERMed has no SIGTERM left to wait for,
        // so one listing is enough. Here the instance is unlisted or not ready, and
        // `flatpak kill` cannot reach either: the recorded process gets the SIGKILL.
        if record.termed && answered {
            break None;
        }
        if Instant::now() >= deadline {
            break None;
        }
        glib::timeout_future(env.poll).await;
    };

    if !record.termed {
        // The intent goes to the record file before the signal. A crash between the two
        // loses the SIGTERM (the app is then only killed, by a later close) instead of
        // sending a second one to an app that is shutting down cleanly, which would
        // kill it. No file write plus `kill` is atomic, so one of the two has to be
        // chosen; this is the one that never costs a session. If the record cannot be
        // written the close still goes ahead: it was asked for, and the failure is
        // logged, here and again by the save that ends the close.
        record.termed = true;
        if let Err(error) = update_flatpak_record(&env.records, &record) {
            log::error!(
                "cannot record that {} is being closed: {error}; a crash now could \
                 SIGTERM it a second time",
                record.app
            );
        }
        match &ready {
            Some((_, targets)) => {
                for &pid in targets {
                    send_signal(pid, libc::SIGTERM);
                }
            }
            None => {
                log::warn!(
                    "no ready Flatpak instance of {} after {:?}; signalling its process",
                    record.app,
                    env.stop_timeout
                );
                record.signal(libc::SIGTERM);
            }
        }
    }
    if wait_until_gone(&record, Instant::now() + env.stop_timeout, &env).await {
        return (record, FlatpakOutcome::Closed);
    }

    log::warn!("{} still running; killing it", record.app);
    record.kill_attempts += 1;
    let grace = Instant::now() + env.kill_grace;
    match ready {
        Some((instance, _)) => {
            run(&[&env.flatpak, "kill", &instance.instance], grace).await;
        }
        None => {
            record.signal(libc::SIGKILL);
        }
    }
    if wait_until_gone(&record, grace, &env).await {
        (record, FlatpakOutcome::Closed)
    } else if record.kill_attempts >= MAX_KILL_ATTEMPTS {
        log::warn!(
            "giving up on {}: still running after {} kills",
            record.app,
            record.kill_attempts
        );
        (record, FlatpakOutcome::GaveUp)
    } else {
        (record, FlatpakOutcome::Stuck)
    }
}

async fn wait_until_gone(record: &FlatpakApp, deadline: Instant, env: &Env) -> bool {
    loop {
        if !record.alive() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        glib::timeout_future(env.poll).await;
    }
}

/// Whether `pid` may be signalled. Never 0 (kill(2) with 0 signals the caller's whole
/// process group, which is the launcher's own), never 1 (init), never the launcher
/// itself, and never anything that does not fit a `pid_t`.
fn signalable(pid: u32) -> bool {
    pid > 1 && i32::try_from(pid).is_ok() && pid != std::process::id()
}

/// Sends `signal` to one process; false if it was refused or failed.
fn send_signal(pid: u32, signal: i32) -> bool {
    if !signalable(pid) {
        log::error!("refusing to send signal {signal} to pid {pid}");
        return false;
    }
    // SAFETY: kill(2) with a pid above 1 other than our own only delivers a signal.
    unsafe { libc::kill(pid as libc::pid_t, signal) == 0 }
}

impl FlatpakApp {
    /// Whether `other` is the same process (a pid and start time).
    fn same_process(&self, other: &FlatpakApp) -> bool {
        self.pid == other.pid && self.start_time == other.start_time
    }

    /// Still running: the process exists, is the same one, and is not a zombie.
    fn alive(&self) -> bool {
        proc_stat(self.pid).is_some_and(|stat| {
            stat.start_time == self.start_time && !matches!(stat.state, 'Z' | 'X')
        })
    }

    /// Sends `signal` to this process if it is still the recorded one, checked right
    /// before sending, so a pid that was reused meanwhile is never signalled.
    fn signal(&self, signal: i32) -> bool {
        self.alive() && send_signal(self.pid, signal)
    }

    /// Whether an instance whose wrapper process started at `started` (clock ticks, as
    /// in [`ProcStat`]; None if it is gone) can have come from this launch, that is, did
    /// not start before it. An older instance of the same app, stuck from before or
    /// opened from the desktop, is not this launch's.
    fn could_come_from(&self, started: Option<u64>) -> bool {
        started.is_some_and(|started| started >= self.start_time)
    }

    /// Whether `instance` is this app's: Flatpak's wrapper is this process, or (should
    /// `flatpak run` fork rather than exec it) a child of it.
    fn owns(&self, instance: &Instance) -> bool {
        instance.app == self.app
            && (instance.pid == self.pid
                || proc_stat(instance.pid).is_some_and(|stat| stat.ppid == self.pid))
    }
}

/// A row of `flatpak ps`.
#[derive(Debug, PartialEq)]
struct Instance {
    instance: String,
    /// The wrapper process, outside the sandbox.
    pid: u32,
    /// The first process inside the sandbox; 0 until Flatpak has written the
    /// instance's sandbox info.
    child_pid: u32,
    app: String,
}

impl Instance {
    /// The processes to send SIGTERM for a clean shutdown; None if the sandbox is not
    /// ready yet.
    fn term_targets(&self) -> Option<Vec<u32>> {
        let is_init = std::fs::read_to_string(format!("/proc/{}/comm", self.child_pid))
            .is_ok_and(|comm| comm.trim() == "bwrap");
        let kids = if is_init {
            children(self.child_pid)
        } else {
            Vec::new()
        };
        term_targets(self.child_pid, is_init, &kids)
    }
}

/// Picks who gets the SIGTERM from the sandbox's first process `child_pid`. That is
/// bwrap's init when it runs one: init ignores signals it has no handler for, so its
/// children, the app itself, get the signal instead, and the init itself only when it
/// has none yet. None when `child_pid` cannot be signalled: it is 0 until Flatpak has
/// written the sandbox info, so the instance is not ready.
fn term_targets(child_pid: u32, is_init: bool, children: &[u32]) -> Option<Vec<u32>> {
    if !signalable(child_pid) {
        return None;
    }
    if !is_init {
        return Some(vec![child_pid]);
    }
    let kids: Vec<u32> = children
        .iter()
        .copied()
        .filter(|&p| signalable(p))
        .collect();
    Some(if kids.is_empty() {
        vec![child_pid]
    } else {
        kids
    })
}

/// Called when a launched Flatpak's process has exited. The launcher closes a Flatpak
/// app through that process, which assumes `flatpak run` execs into the sandbox's
/// wrapper under the same pid. If the process is gone within moments while Flatpak
/// still lists the app, the assumption does not hold on this system, so say so: it then
/// shows up in the journal instead of as an app that cannot be closed.
///
/// The app may take a moment to appear in `flatpak ps`, so this watches for
/// [`EARLY_EXIT_WATCH`] rather than looking once.
pub async fn check_early_exit(record: FlatpakApp) {
    if early_exit(&record, &Env::default(), EARLY_EXIT_WATCH).await {
        log::warn!(
            "the {} process the launcher started has exited, but Flatpak still lists \
             the app: the assumption that `flatpak run` keeps one process id does not \
             hold on this system, so the launcher cannot close this app",
            record.app
        );
    }
}

/// Whether, within `watch`, `flatpak ps` lists an instance of the app that is not the
/// launched process but started no earlier than it, as if this launch were still
/// running although its process is gone. Older instances of the app are not this
/// launch's and are ignored.
async fn early_exit(record: &FlatpakApp, env: &Env, watch: Duration) -> bool {
    let deadline = Instant::now() + watch;
    loop {
        let listed = flatpak_instances(env, Instant::now() + env.kill_grace).await;
        if listed.is_some_and(|instances| {
            instances.iter().any(|i| {
                i.app == record.app
                    && !record.owns(i)
                    && record.could_come_from(proc_stat(i.pid).map(|stat| stat.start_time))
            })
        }) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        glib::timeout_future(env.poll).await;
    }
}

/// The running Flatpak instances; None if `flatpak ps` failed.
async fn flatpak_instances(env: &Env, deadline: Instant) -> Option<Vec<Instance>> {
    let ps = [
        env.flatpak.as_str(),
        "ps",
        "--columns=instance,pid,child-pid,application",
    ];
    match run(&ps, deadline).await {
        Some(Output {
            stdout,
            success: true,
        }) => Some(parse_instances(&stdout)),
        _ => None,
    }
}

fn parse_instances(listed: &str) -> Vec<Instance> {
    listed
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(Instance {
                instance: fields.next()?.to_owned(),
                pid: fields.next()?.parse().ok()?,
                child_pid: fields.next()?.parse().ok()?,
                app: fields.next()?.to_owned(),
            })
        })
        .collect()
}

/// The fields of `/proc/<pid>/stat` the launcher uses.
struct ProcStat {
    state: char,
    ppid: u32,
    /// Clock ticks after boot when the process started.
    start_time: u64,
}

fn proc_stat(pid: u32) -> Option<ProcStat> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// `pid (comm) state ppid …`, start time being field 22. The command name can contain
/// spaces and parentheses, so fields are counted from its last `)`.
fn parse_stat(stat: &str) -> Option<ProcStat> {
    let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    Some(ProcStat {
        state: fields.first()?.chars().next()?,
        ppid: fields.get(1)?.parse().ok()?,
        start_time: fields.get(19)?.parse().ok()?,
    })
}

fn children(pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&child| proc_stat(child).is_some_and(|stat| stat.ppid == pid))
        .collect()
}

fn flatpaks_file() -> PathBuf {
    crate::files::runtime_file("flatpak-apps.json")
}

/// The recorded Flatpak apps. A missing file is the normal empty state; one that cannot
/// be read or parsed is logged, since the next save overwrites it and the apps it named
/// could then never be closed.
fn load_flatpaks(file: &Path) -> Vec<FlatpakApp> {
    crate::files::read_json(file, "the recorded Flatpak apps").unwrap_or_default()
}

fn write_flatpaks(file: &Path, apps: &[FlatpakApp]) -> std::io::Result<()> {
    crate::files::write_json(file, apps)
}

fn save_flatpaks(file: &Path, apps: &[FlatpakApp]) {
    if let Err(error) = write_flatpaks(file, apps) {
        log::error!("cannot record the running Flatpak apps: {error}");
    }
}

/// Replaces the saved record of the same process with `record`, or adds it, leaving the
/// others as they are. It reads and writes without waiting in between, so the close
/// tasks, which share the main context's thread, never interleave their updates.
fn update_flatpak_record(file: &Path, record: &FlatpakApp) -> std::io::Result<()> {
    let mut apps = load_flatpaks(file);
    match apps.iter_mut().find(|saved| saved.same_process(record)) {
        Some(saved) => *saved = record.clone(),
        None => apps.push(record.clone()),
    }
    write_flatpaks(file, &apps)
}

/// `systemctl stop` returns once the scopes are gone. At the time limit the ones still
/// there are killed, by name, so nothing started since the snapshot is touched.
async fn stop_scopes(scopes: &[String], env: &Env) -> bool {
    if scopes.is_empty() {
        return true;
    }
    let deadline = Instant::now() + env.stop_timeout;
    let names = scopes.iter().map(String::as_str);
    let stop: Vec<&str> = [env.systemctl.as_str(), "--user", "stop"]
        .into_iter()
        .chain(names.clone())
        .collect();
    match run(&stop, deadline).await {
        Some(Output { success: true, .. }) => return true,
        // Non-zero also when a scope vanished on its own or was never registered;
        // only a listing shows whether any are actually left.
        Some(Output { success: false, .. }) => {
            if loaded_scopes(env, scopes)
                .await
                .is_some_and(|left| left.is_empty())
            {
                return true;
            }
            log::warn!("systemctl stop failed for {scopes:?}; killing them");
        }
        None => log::warn!(
            "{scopes:?} still running after {:?}; killing them",
            env.stop_timeout
        ),
    }

    let grace = Instant::now() + env.kill_grace;
    let kill: Vec<&str> = [env.systemctl.as_str(), "--user", "kill", "--signal=SIGKILL"]
        .into_iter()
        .chain(names)
        .collect();
    run(&kill, grace).await;
    loop {
        // A listing that fails says nothing; keep polling until the grace ends.
        if let Some(left) = loaded_scopes(env, scopes).await {
            if left.is_empty() {
                return true;
            }
        }
        if Instant::now() >= grace {
            log::warn!("{scopes:?} still there after SIGKILL");
            return false;
        }
        glib::timeout_future(env.poll).await;
    }
}

/// Names of the loaded `vextheater-app-*` scopes; None if they could not be listed.
async fn running_scopes(env: &Env) -> Option<Vec<String>> {
    let list = [
        env.systemctl.as_str(),
        "--user",
        "list-units",
        "--type=scope",
        "--no-legend",
        "--plain",
        ALL_SCOPES,
    ];
    match run(&list, Instant::now() + env.kill_grace).await {
        Some(Output {
            stdout,
            success: true,
        }) => Some(parse_scopes(&stdout)),
        _ => None,
    }
}

fn parse_scopes(listed: &str) -> Vec<String> {
    listed
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.starts_with("vextheater-app-") && unit.ends_with(".scope"))
        .map(String::from)
        .collect()
}

/// Which of `names` are loaded scopes; None if they could not be listed. Unlike
/// [`running_scopes`] this also sees a scope an app made for itself.
async fn loaded_scopes(env: &Env, names: &[String]) -> Option<Vec<String>> {
    let list: Vec<&str> = [
        env.systemctl.as_str(),
        "--user",
        "list-units",
        "--type=scope",
        "--no-legend",
        "--plain",
    ]
    .into_iter()
    .chain(names.iter().map(String::as_str))
    .collect();
    match run(&list, Instant::now() + env.kill_grace).await {
        Some(Output {
            stdout,
            success: true,
        }) => Some(
            stdout
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .filter(|unit| names.iter().any(|name| name == unit))
                .map(String::from)
                .collect(),
        ),
        _ => None,
    }
}

/// One process, as far as finding the scopes an app escaped to needs.
#[derive(Debug, PartialEq)]
struct Proc {
    pid: u32,
    ppid: u32,
    /// The scope the process is in, if it is in one.
    scope: Option<String>,
}

/// Every process now running, with its parent and scope.
fn snapshot_processes() -> Vec<Proc> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            Some(Proc {
                pid,
                ppid: proc_stat(pid)?.ppid,
                scope: std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                    .ok()
                    .and_then(|cgroup| scope_of(&cgroup)),
            })
        })
        .collect()
}

/// The scope named by the last component of a cgroup v2 path (`0::/…/name.scope`).
fn scope_of(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.rsplit('/').next()?;
    unit.ends_with(".scope").then(|| unit.to_owned())
}

/// The scopes the descendants of the processes in `scopes` have moved to: an app that
/// puts its main process in a scope of its own (Chromium does, as `app-*.scope`)
/// leaves the scope the launcher made holding only the wrapper that started it, so
/// stopping that scope alone leaves the app running. Only `app-*` scopes are taken,
/// never a session or other system scope.
fn escaped_scopes(scopes: &[String], procs: &[Proc]) -> Vec<String> {
    let mut pending: Vec<u32> = procs
        .iter()
        .filter(|p| p.scope.as_ref().is_some_and(|scope| scopes.contains(scope)))
        .map(|p| p.pid)
        .collect();
    let mut seen: std::collections::HashSet<u32> = pending.iter().copied().collect();
    let mut escaped: Vec<String> = Vec::new();
    while let Some(parent) = pending.pop() {
        for child in procs.iter().filter(|p| p.ppid == parent) {
            if !seen.insert(child.pid) {
                continue;
            }
            pending.push(child.pid);
            if let Some(scope) = child.scope.as_ref().filter(|scope| {
                scope.starts_with("app-") && !scopes.contains(scope) && !escaped.contains(scope)
            }) {
                escaped.push(scope.clone());
            }
        }
    }
    escaped
}

/// A command that exited.
struct Output {
    stdout: String,
    success: bool,
}

/// Runs a command until it exits or `deadline` passes. None if it timed out or did not
/// start; a command still running at the deadline is left to finish on its own.
async fn run(argv: &[&str], deadline: Instant) -> Option<Output> {
    let argv_os: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE;
    let process = gio::Subprocess::newv(&argv_os, flags)
        .inspect_err(|error| log::warn!("cannot run {argv:?}: {error}"))
        .ok()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    match glib::future_with_timeout(remaining, process.communicate_utf8_future(None)).await {
        // communicate returns once the process has exited.
        Ok(Ok((stdout, _))) => Some(Output {
            stdout: stdout.map(String::from).unwrap_or_default(),
            success: process.is_successful(),
        }),
        Ok(Err(error)) => {
            log::warn!("{argv:?}: {error}");
            None
        }
        Err(_) => None,
    }
}

/// Runs a `systemctl` verb such as `poweroff` or `reboot`. Logind lets the user of the
/// active local session do this without a password; the caller waits on the process
/// to learn whether it was refused.
pub fn systemctl(verb: &str) -> anyhow::Result<gio::Subprocess> {
    gio::Subprocess::newv(
        &[OsStr::new("systemctl"), OsStr::new(verb)],
        gio::SubprocessFlags::NONE,
    )
    .with_context(|| format!("cannot run systemctl {verb}"))
}

/// `systemd-run --scope` moves itself into the new scope and then execs the command,
/// so the subprocess the launcher waits on is the app's main process.
fn scope_argv(systemd_run: &str, unit: &str, command: &str) -> Vec<String> {
    [
        systemd_run,
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        &format!("--unit={unit}"),
        "--",
        "sh",
        "-c",
        command,
    ]
    .map(String::from)
    .to_vec()
}

/// What a desktop entry says about itself, for the field codes that stand for it.
#[derive(Debug, Default, PartialEq)]
struct EntryFields {
    /// The name in the user's language, for `%c`.
    name: Option<String>,
    /// The `Icon` key, for `%i`.
    icon: Option<String>,
    /// Where the desktop file is, for `%k`.
    location: Option<String>,
}

impl EntryFields {
    fn of(info: &gio_unix::DesktopAppInfo) -> EntryFields {
        EntryFields {
            name: Some(info.name().to_string()),
            icon: info.string("Icon").map(|icon| icon.to_string()),
            location: info
                .filename()
                .map(|path| path.to_string_lossy().into_owned()),
        }
    }
}

/// The shell command that runs a desktop entry's Exec line: its arguments, parsed by
/// the Desktop Entry spec's rules, each quoted for `sh`.
fn desktop_command(exec: &str, entry: &EntryFields) -> anyhow::Result<String> {
    let argv = exec_argv(exec, entry)?;
    let quoted: Vec<String> = argv.iter().map(|arg| shell_quote(arg)).collect();
    Ok(format!("exec {}", quoted.join(" ")))
}

/// One argument of an Exec line as written: its text with the quoting taken off, and
/// whether any of it was quoted, which is what makes an empty argument one that counts.
struct Word {
    text: String,
    quoted: bool,
}

/// Splits an Exec line into arguments (Desktop Entry spec, "The Exec key"), then expands
/// the field codes in each, so a name or path with spaces in it stays one argument.
///
/// Arguments are separated by unquoted spaces; inside double quotes a backslash escapes
/// `"`, `` ` ``, `$` and `\`. Single quotes have no special meaning. Then, per argument:
/// `%%` becomes `%`, `%c` the name, `%k` the location of the desktop file, and an
/// argument that is just `%i` the two arguments `--icon` and the icon, or none without
/// an icon. The codes that stand for files and URLs (`%f %F %u %U`, and the deprecated
/// `%d %D %n %N %v %m`) are dropped, since the launcher passes none. An unquoted argument
/// that comes to nothing is left out; a quoted one stays, empty.
fn exec_argv(exec: &str, entry: &EntryFields) -> anyhow::Result<Vec<String>> {
    let argv: Vec<String> = split_exec(exec)?
        .into_iter()
        .flat_map(|word| expand_word(word, entry))
        .collect();
    if argv.is_empty() {
        bail!("empty Exec line");
    }
    Ok(argv)
}

fn split_exec(exec: &str) -> anyhow::Result<Vec<Word>> {
    let mut words = Vec::new();
    let mut current: Option<Word> = None;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => words.extend(current.take()),
            '"' => {
                let word = current.get_or_insert(Word {
                    text: String::new(),
                    quoted: false,
                });
                word.quoted = true;
                loop {
                    match chars.next() {
                        None => bail!("unterminated quote in Exec line: {exec}"),
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(escaped @ ('"' | '`' | '$' | '\\')) => word.text.push(escaped),
                            Some(other) => {
                                word.text.push('\\');
                                word.text.push(other);
                            }
                            None => bail!("unterminated quote in Exec line: {exec}"),
                        },
                        Some(other) => word.text.push(other),
                    }
                }
            }
            other => current
                .get_or_insert(Word {
                    text: String::new(),
                    quoted: false,
                })
                .text
                .push(other),
        }
    }
    words.extend(current);
    Ok(words)
}

/// The arguments one word of an Exec line stands for.
fn expand_word(word: Word, entry: &EntryFields) -> Vec<String> {
    if !word.quoted && word.text == "%i" {
        return match entry.icon.as_deref().filter(|icon| !icon.is_empty()) {
            Some(icon) => vec!["--icon".to_owned(), icon.to_owned()],
            None => Vec::new(),
        };
    }
    let mut expanded = String::with_capacity(word.text.len());
    let mut chars = word.text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek().copied()) {
            ('%', Some('%')) => {
                chars.next();
                expanded.push('%');
            }
            ('%', Some('c')) => {
                chars.next();
                expanded.push_str(entry.name.as_deref().unwrap_or_default());
            }
            ('%', Some('k')) => {
                chars.next();
                expanded.push_str(entry.location.as_deref().unwrap_or_default());
            }
            // `%i` inside a longer argument has no meaning in the spec; it is dropped.
            ('%', Some(code)) if "fFuUidDnNvm".contains(code) => {
                chars.next();
            }
            _ => expanded.push(c),
        }
    }
    if expanded.is_empty() && !word.quoted {
        Vec::new()
    } else {
        vec![expanded]
    }
}

pub(crate) fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_the_command_in_a_named_scope() {
        assert_eq!(
            scope_argv("systemd-run", "vextheater-app-1-0", "exec mpv"),
            [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--unit=vextheater-app-1-0",
                "--",
                "sh",
                "-c",
                "exec mpv"
            ]
        );
    }

    #[test]
    fn parses_scope_names_from_list_units() {
        let listed = "vextheater-app-12-0.scope loaded active running sh -c brave\n\
                      vextheater-app-12-1.scope loaded deactivating stop-sigterm sh\n\
                      app-gnome-org.gnome.Nautilus-5.scope loaded active running\n\
                      \n";
        assert_eq!(
            parse_scopes(listed),
            ["vextheater-app-12-0.scope", "vextheater-app-12-1.scope"]
        );
        assert!(parse_scopes("").is_empty());
    }

    #[test]
    fn reads_the_scope_from_a_cgroup_path() {
        let cgroup = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/\
                      app-org.chromium.Chromium-60037.scope\n";
        assert_eq!(
            scope_of(cgroup).as_deref(),
            Some("app-org.chromium.Chromium-60037.scope")
        );
        assert_eq!(
            scope_of("0::/user.slice/user-1000.slice/user@1000.service/vextheater.service\n"),
            None
        );
        assert_eq!(scope_of(""), None);
    }

    fn proc(pid: u32, ppid: u32, scope: Option<&str>) -> Proc {
        Proc {
            pid,
            ppid,
            scope: scope.map(String::from),
        }
    }

    // Brave's wrapper stays in the launcher's scope and Brave moves to its own: that
    // one, and only that one, is found, with the helpers it starts in it.
    #[test]
    fn finds_the_scope_an_app_moved_itself_to() {
        let ours = ["vextheater-app-1-0.scope".to_owned()];
        let procs = [
            proc(1, 0, Some("init.scope")),
            proc(10, 1, Some("session-2.scope")),
            proc(20, 10, Some("vextheater-app-1-0.scope")),
            proc(21, 20, Some("app-org.chromium.Chromium-21.scope")),
            proc(22, 21, Some("app-org.chromium.Chromium-21.scope")),
            // Not ours: a window of another app, and a session below the launcher.
            proc(30, 1, Some("app-org.chromium.Chromium-30.scope")),
            proc(31, 20, Some("session-3.scope")),
            proc(32, 20, None),
        ];
        assert_eq!(
            escaped_scopes(&ours, &procs),
            ["app-org.chromium.Chromium-21.scope"]
        );
        assert!(escaped_scopes(&[], &procs).is_empty());
    }

    // Grandchildren count, and a loop in the process table cannot hang the search.
    #[test]
    fn follows_descendants_through_helpers() {
        let ours = ["vextheater-app-1-0.scope".to_owned()];
        let procs = [
            proc(20, 10, Some("vextheater-app-1-0.scope")),
            proc(21, 20, Some("vextheater-app-1-0.scope")),
            proc(22, 21, Some("app-x-22.scope")),
            proc(23, 22, Some("app-y-23.scope")),
            proc(24, 23, Some("app-y-23.scope")),
            proc(25, 24, Some("app-x-22.scope")),
        ];
        assert_eq!(
            escaped_scopes(&ours, &procs),
            ["app-x-22.scope", "app-y-23.scope"]
        );
    }

    #[test]
    fn parses_flatpak_instances() {
        let listed = "1234567 4001 4010 com.brave.Browser\nbroken line\n89 5 6 org.test.App\n";
        assert_eq!(
            parse_instances(listed),
            [
                Instance {
                    instance: "1234567".into(),
                    pid: 4001,
                    child_pid: 4010,
                    app: "com.brave.Browser".into()
                },
                Instance {
                    instance: "89".into(),
                    pid: 5,
                    child_pid: 6,
                    app: "org.test.App".into()
                },
            ]
        );
    }

    #[test]
    fn parses_proc_stat_with_awkward_names() {
        let stat = "4242 (my (odd) app) S 17 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 \
                    20 0 1 0 987654 12345678 300 18446744073709551615";
        let parsed = parse_stat(stat).unwrap();
        assert_eq!(parsed.state, 'S');
        assert_eq!(parsed.ppid, 17);
        assert_eq!(parsed.start_time, 987654);
        assert!(parse_stat("4242 (truncated) S").is_none());
    }

    #[test]
    fn never_signals_pid_0_pid_1_ourselves_or_an_out_of_range_pid() {
        let me = std::process::id();
        assert!(!signalable(0));
        assert!(!signalable(1));
        assert!(!signalable(me));
        assert!(!signalable(u32::MAX));
        assert!(!signalable(i32::MAX as u32 + 1));
        assert!(signalable(me + 1));
        // The guard is in send_signal itself: had these gone through, kill(0, ..) would
        // have signalled this whole test process group.
        assert!(!send_signal(0, libc::SIGTERM));
        assert!(!send_signal(1, libc::SIGTERM));
        assert!(!send_signal(me, libc::SIGTERM));
    }

    #[test]
    fn picks_the_sigterm_targets_in_the_sandbox() {
        // Not ready yet: flatpak ps shows child-pid 0 until the sandbox info exists.
        assert_eq!(term_targets(0, false, &[]), None);
        assert_eq!(term_targets(0, true, &[10]), None);
        assert_eq!(term_targets(1, false, &[]), None);
        // An ordinary first process is signalled itself.
        assert_eq!(term_targets(500, false, &[]), Some(vec![500]));
        // bwrap's init ignores SIGTERM: its children are signalled instead,
        assert_eq!(term_targets(500, true, &[501, 502]), Some(vec![501, 502]));
        // never pid 0 or 1 among them,
        assert_eq!(term_targets(500, true, &[0, 1, 503]), Some(vec![503]));
        // and the init itself when it has no children yet.
        assert_eq!(term_targets(500, true, &[]), Some(vec![500]));
        assert_eq!(term_targets(500, true, &[0, 1]), Some(vec![500]));
    }

    #[test]
    fn this_process_is_alive_and_a_changed_start_time_is_not() {
        let pid = std::process::id();
        let start_time = proc_stat(pid).unwrap().start_time;
        let me = FlatpakApp {
            app: "x".into(),
            pid,
            start_time,
            termed: false,
            kill_attempts: 0,
        };
        assert!(me.alive());
        let reused = FlatpakApp {
            start_time: start_time + 1,
            ..me
        };
        assert!(!reused.alive());
    }

    #[test]
    fn only_an_instance_that_started_no_earlier_can_come_from_the_launch() {
        let launch = FlatpakApp {
            app: "x".into(),
            pid: 10,
            start_time: 500,
            termed: false,
            kill_attempts: 0,
        };
        assert!(launch.could_come_from(Some(500)));
        assert!(launch.could_come_from(Some(501)));
        assert!(!launch.could_come_from(Some(499)));
        assert!(!launch.could_come_from(None));
    }

    #[test]
    fn splits_exec_lines_by_the_spec() {
        let none = EntryFields::default();
        assert_eq!(exec_argv("firefox %u", &none).unwrap(), ["firefox"]);
        assert_eq!(
            exec_argv("app %F --flag", &none).unwrap(),
            ["app", "--flag"]
        );
        assert_eq!(exec_argv("app \"\" x", &none).unwrap(), ["app", "", "x"]);
        assert_eq!(
            exec_argv(
                "/usr/bin/flatpak run --branch=stable io.example.App @@u %U @@",
                &none
            )
            .unwrap(),
            [
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "io.example.App",
                "@@u",
                "@@"
            ]
        );
        assert!(exec_argv("   ", &none).is_err());
        // A line of nothing but codes that are dropped has nothing left to run.
        assert!(exec_argv("%U %f", &none).is_err());
    }

    fn entry() -> EntryFields {
        EntryFields {
            name: Some("My Cool App".into()),
            icon: Some("my-cool-app".into()),
            location: Some("/home/me/my apps/cool.desktop".into()),
        }
    }

    // %c and %k stay one argument whatever is in them, quoted or not.
    #[test]
    fn the_name_and_the_location_are_each_one_argument() {
        assert_eq!(
            exec_argv("app %c %k", &entry()).unwrap(),
            ["app", "My Cool App", "/home/me/my apps/cool.desktop"]
        );
        assert_eq!(
            exec_argv(r#"app --title="%c" "--from=%k""#, &entry()).unwrap(),
            [
                "app",
                "--title=My Cool App",
                "--from=/home/me/my apps/cool.desktop"
            ]
        );
        // Without them they are nothing, and an argument that was only them goes.
        let none = EntryFields::default();
        assert_eq!(exec_argv("app %c %k x", &none).unwrap(), ["app", "x"]);
        assert_eq!(exec_argv("app --t=%c", &none).unwrap(), ["app", "--t="]);
    }

    // %i is two arguments with an icon, none without, and nothing inside another one.
    #[test]
    fn the_icon_is_two_arguments_or_none() {
        assert_eq!(
            exec_argv("app %i run", &entry()).unwrap(),
            ["app", "--icon", "my-cool-app", "run"]
        );
        let without = EntryFields {
            icon: None,
            ..entry()
        };
        assert_eq!(exec_argv("app %i run", &without).unwrap(), ["app", "run"]);
        let empty = EntryFields {
            icon: Some(String::new()),
            ..entry()
        };
        assert_eq!(exec_argv("app %i run", &empty).unwrap(), ["app", "run"]);
        assert_eq!(
            exec_argv("app --icon=%i", &entry()).unwrap(),
            ["app", "--icon="]
        );
    }

    // What a code stands for is never read again as a code, a quote or a space.
    #[test]
    fn what_a_code_expands_to_is_not_parsed_again() {
        let tricky = EntryFields {
            name: Some(r#"50% "off" %f $HOME"#.into()),
            ..EntryFields::default()
        };
        assert_eq!(
            exec_argv("app %c", &tricky).unwrap(),
            ["app", r#"50% "off" %f $HOME"#]
        );
    }

    #[test]
    fn a_flatpak_with_an_installation_directory_is_installed() {
        let dir = std::env::temp_dir().join(format!("vextheater-apps-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("org.example.Here")).unwrap();
        let dirs = [dir.clone()];
        assert!(flatpak_installed("org.example.Here", &dirs));
        assert!(!flatpak_installed("org.example.NotHere", &dirs));
        assert!(!flatpak_installed("../vextheater-apps-x", &dirs));
        assert!(!flatpak_installed("", &dirs));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_desktop_and_flatpak_actions_can_be_missing() {
        assert!(is_installed(&Action::Command("no-such-program".into())));
        assert!(is_installed(&Action::Submenu("Games".into())));
        assert!(!is_installed(&Action::Desktop(
            "no.such.App.desktop".into()
        )));
        assert!(!is_installed(&Action::Flatpak("no.such.App".into())));
    }

    #[test]
    fn quotes_for_the_shell() {
        assert_eq!(shell_quote("io.example.App"), "'io.example.App'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }
}

#[cfg(test)]
mod exec_tests {
    use super::*;

    /// Runs `desktop_command(exec)` through sh with `printf` standing in for the app,
    /// one argument per line in brackets, and returns what it printed.
    fn argv_seen(exec: &str) -> String {
        argv_seen_for(exec, &EntryFields::default())
    }

    fn argv_seen_for(exec: &str, entry: &EntryFields) -> String {
        // The lifecycle tests write and then run a stub script. A fork while that
        // script is open for writing leaves the child holding it, and running it then
        // fails with "Text file busy" until the child execs. Waiting for the write to
        // finish first keeps this fork clear of it.
        super::lifecycle_tests::stub_script();
        let command = desktop_command(exec, entry).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", &command])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn keeps_spaces_inside_quoted_arguments() {
        assert_eq!(argv_seen(r#"printf "[%%s]\n" "a  b" c"#), "[a  b]\n[c]\n");
    }

    #[test]
    fn unescapes_quoted_specials_and_keeps_them_literal() {
        assert_eq!(
            argv_seen(r#"printf "[%%s]\n" "q\"d\\b\$HOME\`x" '$(true)'"#),
            "[q\"d\\b$HOME`x]\n['$(true)']\n"
        );
    }

    #[test]
    fn drops_field_codes_and_unescapes_percent() {
        assert_eq!(argv_seen(r#"printf "[%%s]\n" %U 100%% %f"#), "[100%]\n");
    }

    // Through sh, as the launcher runs it: a name and a path with spaces and a quote in
    // them arrive as single arguments, the icon as two.
    #[test]
    fn names_and_paths_with_spaces_reach_the_program_whole() {
        let entry = EntryFields {
            name: Some("Bob's \"Big\" App".into()),
            icon: Some("/icons/big app.svg".into()),
            location: Some("/home/me/my apps/big.desktop".into()),
        };
        assert_eq!(
            argv_seen_for(r#"printf "[%%s]\n" %i %c %k"#, &entry),
            "[--icon]\n[/icons/big app.svg]\n[Bob's \"Big\" App]\n[/home/me/my apps/big.desktop]\n"
        );
        // Without an icon there is no --icon.
        let without = EntryFields {
            icon: None,
            ..entry
        };
        assert_eq!(
            argv_seen_for(r#"printf "[%%s]\n" %i %c"#, &without),
            "[Bob's \"Big\" App]\n"
        );
    }

    // The fields come from a desktop file as GIO reads it. GIO refuses an entry whose
    // program it cannot find, hence `sh`.
    #[test]
    fn the_fields_are_read_from_a_desktop_file() {
        let dir = std::env::temp_dir().join(format!("vextheater-desktop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big app.desktop");
        std::fs::write(
            &path,
            "[Desktop Entry]\nType=Application\nName=Big App\nIcon=big-app\n\
             Exec=sh %i %c %k\n",
        )
        .unwrap();
        let info = gio_unix::DesktopAppInfo::from_filename(&path).unwrap();
        let fields = EntryFields::of(&info);
        assert_eq!(fields.name.as_deref(), Some("Big App"));
        assert_eq!(fields.icon.as_deref(), Some("big-app"));
        assert_eq!(fields.location.as_deref(), path.to_str());
        let exec = info.commandline().unwrap();
        assert_eq!(
            exec_argv(&exec.to_string_lossy(), &fields).unwrap(),
            ["sh", "--icon", "big-app", "Big App", path.to_str().unwrap()]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_an_unterminated_quote() {
        assert!(desktop_command(r#"app "unterminated"#, &EntryFields::default()).is_err());
    }
}

/// The start and close lifecycle, end to end: real processes, a stub `flatpak` and a
/// stub `systemctl` in a scratch directory, and millisecond timings.
#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::cell::RefCell;
    use std::future::Future;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::OnceLock;

    const APP: &str = "org.example.App";
    const OTHER_APP: &str = "org.example.Other";
    const SCOPE: &str = "vextheater-app-t-0.scope";

    /// One script behind both stubs; it acts as the program it is invoked as and keeps
    /// its answers and logs in its own directory, which tests fill in.
    const STUB: &str = r#"#!/bin/sh
d=$(dirname "$0")
case "$(basename "$0")" in
flatpak)
  case "$1" in
  ps) [ -e "$d/ps_fail" ] && exit 1; [ -e "$d/ps.txt" ] && cat "$d/ps.txt"; exit 0 ;;
  kill) echo "$2" >> "$d/flatpak-kill.log"; exit 0 ;;
  run) exec sh -c "$(cat "$d/run.sh")" stub $(cat "$d/run_args") ;;
  esac ;;
systemd-run)
  echo "$*" >> "$d/systemd-run.log"
  while [ "$1" != "--" ]; do shift; done; shift; exec "$@" ;;
systemctl)
  echo "$*" >> "$d/systemctl.log"
  case "$2" in
  list-units) [ -e "$d/list_fail" ] && exit 1; [ -e "$d/units.txt" ] && cat "$d/units.txt"; exit 0 ;;
  stop) [ -e "$d/stop_hang" ] && exec sleep 3
        [ -e "$d/stop_fail" ] && exit 1
        [ -e "$d/stop_term_pid" ] && kill -TERM "$(cat "$d/stop_term_pid")" 2>/dev/null; exit 0 ;;
  kill) [ -e "$d/kill_clears" ] && : > "$d/units.txt"; exit 0 ;;
  esac ;;
esac
exit 1
"#;

    /// Shuts down on SIGTERM, logging it.
    const POLITE: &str = r#"trap 'echo term >> "$1"; exit 0' TERM
touch "$1.ready"; while :; do sleep 0.05; done"#;
    /// Logs SIGTERM and carries on; only SIGKILL stops it.
    const STUBBORN: &str = r#"trap 'echo term >> "$1"' TERM
touch "$1.ready"; while :; do sleep 0.05; done"#;
    /// Chromium-like: the first SIGTERM starts a clean shutdown that takes `$2` ticks of
    /// 50 ms; a second one kills it on the spot, losing its session.
    const CHROMIUM: &str = r#"n=0; stopping=0; i=0
trap 'n=$((n+1)); echo term >> "$1"; if [ $n -ge 2 ]; then echo died >> "$1"; exit 1; fi; stopping=1' TERM
touch "$1.ready"
while :; do
  sleep 0.05
  if [ $stopping = 1 ]; then i=$((i+1)); if [ $i -ge $2 ]; then echo clean >> "$1"; exit 0; fi; fi
done"#;
    /// Stands in for Flatpak's wrapper: runs while process `$1` does.
    const WATCHER: &str = r#"while [ -r /proc/$1/stat ]; do sleep 0.05; done"#;

    pub(super) fn stub_script() -> &'static Path {
        static STUBS: OnceLock<PathBuf> = OnceLock::new();
        STUBS.get_or_init(|| {
            // Written once, before any test forks a helper, so it is never executed
            // while another thread's child still holds it open for writing.
            let dir = std::env::temp_dir().join(format!("vextheater-stub-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("stub.sh");
            std::fs::write(&script, STUB).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            script
        })
    }

    /// Runs `future` on a main context of its own, so tests can run in parallel.
    fn block_on<F: Future>(future: F) -> F::Output {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| context.block_on(future))
            .unwrap()
    }

    /// A scratch directory with the stubs in it. Processes started through it are
    /// killed when it is dropped.
    struct Lab {
        dir: PathBuf,
        pids: RefCell<Vec<u32>>,
    }

    impl Lab {
        fn new() -> Lab {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let script = stub_script();
            let dir = script
                .parent()
                .unwrap()
                .join(format!("lab-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).unwrap();
            for name in ["flatpak", "systemctl", "systemd-run"] {
                symlink(script, dir.join(name)).unwrap();
            }
            Lab {
                dir,
                pids: RefCell::default(),
            }
        }

        /// Timings in milliseconds: `stop` is the stop timeout.
        fn env(&self, stop: u64) -> Rc<Env> {
            Rc::new(Env {
                stop_timeout: Duration::from_millis(stop),
                kill_grace: Duration::from_millis(1000),
                poll: Duration::from_millis(20),
                flatpak: self.dir.join("flatpak").to_string_lossy().into_owned(),
                systemctl: self.dir.join("systemctl").to_string_lossy().into_owned(),
                systemd_run: self.dir.join("systemd-run").to_string_lossy().into_owned(),
                records: self.dir.join("records.json"),
            })
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        /// What the script named `log` wrote to its log, one word per line.
        fn log(&self, log: &str) -> String {
            std::fs::read_to_string(self.path(log)).unwrap_or_default()
        }

        fn write(&self, name: &str, text: &str) {
            write_replacing(&self.path(name), text);
        }

        /// Writes `text` to `name` after `ms` milliseconds.
        fn write_later(&self, ms: u64, name: &str, text: String) {
            let path = self.path(name);
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_millis(ms)).await;
                write_replacing(&path, &text);
            });
        }

        /// Starts `script` as a plain child, returning once it has installed its signal
        /// handlers.
        fn spawn(&self, script: &str, log: &str, args: &[&str]) -> u32 {
            let log_path = self.path(log);
            let child = Command::new("sh")
                .args(["-c", script, "stub"])
                .arg(&log_path)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            self.pids.borrow_mut().push(pid);
            // Reaped as soon as it exits, as init would, so it is gone for `kill -0`.
            std::thread::spawn(move || {
                let mut child = child;
                let _ = child.wait();
            });
            wait_for(&self.path(&format!("{log}.ready")));
            pid
        }

        /// Starts `script` the way the launcher starts an app: a `gio::Subprocess`.
        fn process(&self, script: &str, args: &[&str]) -> gio::Subprocess {
            let mut argv = vec!["sh".to_owned(), "-c".into(), script.into(), "stub".into()];
            argv.extend(args.iter().map(|arg| arg.to_string()));
            let argv: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
            let process = gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE).unwrap();
            self.pids.borrow_mut().push(pid_of(&process));
            process
        }

        /// A Flatpak app started the way the launcher starts one: `start_with` runs the
        /// stub `flatpak run`, which runs `script` with `args` as the app's wrapper
        /// process, and records it in `env`'s record file.
        fn start_flatpak(&self, env: &Env, script: &str, args: &[&str]) -> Running {
            self.write("run.sh", script);
            self.write("run_args", &args.join(" "));
            let running = start_with(&Action::Flatpak(APP.into()), env).unwrap();
            self.pids.borrow_mut().push(pid_of(&running.process));
            running
        }

        /// A launched ordinary app in the scope `scope`.
        fn launched_scoped(&self, scope: &str, script: &str, log: &str) -> Running {
            let log_path = self.path(log);
            let process = self.process(script, &[log_path.to_str().unwrap()]);
            wait_for(&self.path(&format!("{log}.ready")));
            Running {
                id: "vextheater-app-test".into(),
                scope: Some(scope.into()),
                flatpak: None,
                process,
                started: Instant::now(),
            }
        }
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            for pid in self.pids.borrow().iter() {
                // SAFETY: a test helper that was started by this lab; at worst it is gone.
                unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn pid_of(process: &gio::Subprocess) -> u32 {
        process.identifier().unwrap().parse().unwrap()
    }

    fn write_replacing(path: &Path, text: &str) {
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, text).unwrap();
        std::fs::rename(temp, path).unwrap();
    }

    fn wait_for(path: &Path) {
        for _ in 0..300 {
            if path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("{} never appeared", path.display());
    }

    /// A `flatpak ps` line: this wrapper process and sandbox first process.
    fn listing(wrapper: u32, child: u32) -> String {
        format!("1234567 {wrapper} {child} {APP}\n")
    }

    fn pid_gone(pid: u32) -> bool {
        proc_stat(pid).is_none_or(|stat| matches!(stat.state, 'Z' | 'X'))
    }

    // Item 1: signalling the launcher-side process before the instance is listed takes
    // the sandbox down with it, so the app never shuts down cleanly.
    #[test]
    fn an_instance_not_listed_yet_is_waited_for_not_signalled() {
        let lab = Lab::new();
        let sandbox = lab.spawn(POLITE, "sandbox.log", &[]);
        let env = lab.env(3000);
        let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
        let wrapper = app.flatpak.as_ref().unwrap().pid;
        let result = block_on(async {
            lab.write_later(250, "ps.txt", listing(wrapper, sandbox));
            stop_all_with(Some(app), env).await
        });
        assert!(result.is_ok());
        assert_eq!(lab.log("sandbox.log"), "term\n");
        assert!(!lab.path("flatpak-kill.log").exists());
    }

    // Item 3: an instance listed with child-pid 0 is not ready, not a failed kill.
    #[test]
    fn a_not_ready_instance_is_waited_for_not_signalled() {
        let lab = Lab::new();
        let sandbox = lab.spawn(POLITE, "sandbox.log", &[]);
        let env = lab.env(3000);
        let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
        let wrapper = app.flatpak.as_ref().unwrap().pid;
        lab.write("ps.txt", &listing(wrapper, 0));
        let result = block_on(async {
            lab.write_later(250, "ps.txt", listing(wrapper, sandbox));
            stop_all_with(Some(app), env).await
        });
        assert!(result.is_ok());
        assert_eq!(lab.log("sandbox.log"), "term\n");
        assert!(!lab.path("flatpak-kill.log").exists());
    }

    /// An app that ignores SIGTERM and whose instance `ps` never makes ready: one
    /// SIGTERM to the recorded process at the limit, then SIGKILL.
    fn assert_termed_once_then_killed(lab: &Lab) {
        let log = lab.path("app.log");
        let env = lab.env(1500);
        let app = lab.start_flatpak(&env, STUBBORN, &[log.to_str().unwrap()]);
        wait_for(&lab.path("app.log.ready"));
        let record = app.flatpak.clone().unwrap();
        if !lab.path("ps_fail").exists() && !lab.path("ps.txt").exists() {
            // Neither a failing nor an empty listing: the not-ready case.
            lab.write("ps.txt", &listing(record.pid, 0));
        }
        let started = Instant::now();
        let result = block_on(stop_all_with(Some(app), env));
        assert!(result.is_ok(), "the app should be gone");
        assert!(!record.alive());
        assert_eq!(lab.log("app.log"), "term\n", "exactly one SIGTERM");
        assert!(
            started.elapsed() >= Duration::from_millis(1500),
            "no signal before the limit"
        );
    }

    // Item 3, at the limit.
    #[test]
    fn a_never_ready_instance_gets_one_sigterm_then_sigkill() {
        assert_termed_once_then_killed(&Lab::new());
    }

    // Item 5: `flatpak ps` failing throughout.
    #[test]
    fn a_failing_flatpak_ps_still_gets_a_sigterm_before_the_sigkill() {
        let lab = Lab::new();
        lab.write("ps_fail", "");
        assert_termed_once_then_killed(&lab);
    }

    // The instance never being listed gets the same treatment.
    #[test]
    fn an_instance_never_listed_gets_one_sigterm_then_sigkill() {
        let lab = Lab::new();
        lab.write("ps.txt", "");
        assert_termed_once_then_killed(&lab);
    }

    // One SIGTERM per process: a Chromium-like app that needs longer than the stop
    // timeout to shut down is closed over two closes, and the second must not term it.
    #[test]
    fn a_slow_chromium_like_app_gets_one_sigterm_across_closes() {
        let lab = Lab::new();
        let sandbox = lab.spawn(CHROMIUM, "sandbox.log", &["60"]);
        let env = lab.env(800);
        let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
        let wrapper = app.flatpak.as_ref().unwrap().pid;
        lab.write("ps.txt", &listing(wrapper, sandbox));
        block_on(async {
            let first = stop_all_with(Some(app), env).await;
            assert!(
                matches!(first, Err(StopError::Timeout)),
                "still shutting down"
            );
            // Generous: the app needs 3 s, and a loaded machine can stretch that.
            let again = stop_all_with(None, lab.env(8000)).await;
            assert!(again.is_ok(), "the second close only waits");
        });
        assert_eq!(lab.log("sandbox.log"), "term\nclean\n");
    }

    /// Ignores SIGTERM like [`STUBBORN`], but logs whether the record file (`$2`) already
    /// said "being closed" when the signal came, and keeps a copy of the file as it was
    /// then (`$2.at-signal`).
    const RECORDING: &str = r#"trap 'if grep -q "\"termed\":true" "$2"; then echo recorded >> "$1"; else echo unrecorded >> "$1"; fi; cp "$2" "$2.at-signal"' TERM
touch "$1.ready"; while :; do sleep 0.05; done"#;

    // The intent to SIGTERM is durable before the signal is sent, and a launcher that
    // crashed right after signalling, and restarts from that record, sends no second.
    #[test]
    fn the_intent_is_recorded_before_the_sigterm_and_a_restart_sends_no_second() {
        let lab = Lab::new();
        let records = lab.path("records.json");
        let sandbox = lab.spawn(RECORDING, "sandbox.log", &[records.to_str().unwrap()]);
        let env = lab.env(500);
        let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
        let wrapper = app.flatpak.as_ref().unwrap().pid;
        lab.write("ps.txt", &listing(wrapper, sandbox));

        let first = block_on(stop_all_with(Some(app), env));
        assert!(
            matches!(first, Err(StopError::Timeout)),
            "it ignores SIGTERM"
        );
        assert_eq!(lab.log("sandbox.log"), "recorded\n");
        let at_signal = load_flatpaks(&lab.path("records.json.at-signal"));
        assert_eq!(at_signal.len(), 1);
        assert!(at_signal[0].termed, "{at_signal:?}");

        // The launcher crashed after signalling: all that is left is the record as it
        // was then. The close that resumes from it must not signal again.
        std::fs::copy(lab.path("records.json.at-signal"), &records).unwrap();
        let again = block_on(stop_all_with(None, lab.env(500)));
        assert!(matches!(again, Err(StopError::Timeout)));
        assert_eq!(lab.log("sandbox.log"), "recorded\n", "no second SIGTERM");
    }

    // Closes that run side by side each record their own app, and none loses another's.
    #[test]
    fn closing_several_apps_at_once_records_each_without_losing_any() {
        let lab = Lab::new();
        let first = lab.spawn(STUBBORN, "first.log", &[]);
        let second = lab.spawn(STUBBORN, "second.log", &[]);
        let record = |pid: u32| FlatpakApp {
            app: APP.into(),
            pid,
            start_time: proc_stat(pid).unwrap().start_time,
            termed: false,
            kill_attempts: 0,
        };
        let env = lab.env(500);
        save_flatpaks(&env.records, &[record(first), record(second)]);
        lab.write(
            "ps.txt",
            &format!("{}{}", listing(first, first), listing(second, second)),
        );

        let result = block_on(stop_all_with(None, env));
        assert!(matches!(result, Err(StopError::Timeout)));
        assert_eq!(lab.log("first.log"), "term\n");
        assert_eq!(lab.log("second.log"), "term\n");
        let saved = load_flatpaks(&lab.path("records.json"));
        assert_eq!(saved.len(), 2, "{saved:?}");
        assert!(saved.iter().all(|app| app.termed), "{saved:?}");
    }

    #[test]
    fn updating_a_record_keeps_the_others_and_adds_a_missing_one() {
        let lab = Lab::new();
        let file = lab.path("records.json");
        let record = |pid: u32| FlatpakApp {
            app: APP.into(),
            pid,
            start_time: 7,
            termed: false,
            kill_attempts: 0,
        };
        save_flatpaks(&file, &[record(10), record(11)]);

        let termed = FlatpakApp {
            termed: true,
            ..record(11)
        };
        update_flatpak_record(&file, &termed).unwrap();
        assert_eq!(load_flatpaks(&file), [record(10), termed.clone()]);

        update_flatpak_record(&file, &record(12)).unwrap();
        assert_eq!(load_flatpaks(&file), [record(10), termed, record(12)]);
    }

    // A record that cannot be written is an error for the caller, and the close that
    // could not record its intent still closes the app, once.
    #[test]
    fn a_record_that_cannot_be_written_does_not_stop_the_close() {
        let lab = Lab::new();
        let blocker = lab.path("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let unwritable = blocker.join("records.json");
        let record = FlatpakApp {
            app: APP.into(),
            pid: 10,
            start_time: 7,
            termed: true,
            kill_attempts: 0,
        };
        assert!(update_flatpak_record(&unwritable, &record).is_err());

        let sandbox = lab.spawn(POLITE, "sandbox.log", &[]);
        let mut env = (*lab.env(3000)).clone();
        env.records = unwritable;
        let env = Rc::new(env);
        let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
        let wrapper = app.flatpak.as_ref().unwrap().pid;
        lab.write("ps.txt", &listing(wrapper, sandbox));
        let result = block_on(stop_all_with(Some(app), env));
        assert!(result.is_ok());
        assert_eq!(lab.log("sandbox.log"), "term\n");
    }

    // The start half of the lifecycle: `start_with` records a Flatpak launch in the
    // record file it is given, as the close reads it.
    #[test]
    fn starting_a_flatpak_records_it_in_the_records_file() {
        let lab = Lab::new();
        let sandbox = lab.spawn(POLITE, "sandbox.log", &[]);
        let env = lab.env(3000);
        let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
        let saved = load_flatpaks(&env.records);
        assert_eq!(saved, [app.flatpak.clone().unwrap()]);
        assert_eq!(saved[0].app, APP);
        assert_eq!(saved[0].pid, pid_of(&app.process));
        assert!(!saved[0].termed);
        assert!(saved[0].start_time > 0);
    }

    // Start, then close, end to end: the launch is closed through the record that
    // `start_with` wrote, whether the launcher still holds the app or crashed and
    // only the record file is left.
    #[test]
    fn a_started_flatpak_is_closed_through_its_record() {
        for crashed in [false, true] {
            let lab = Lab::new();
            let sandbox = lab.spawn(POLITE, "sandbox.log", &[]);
            let env = lab.env(3000);
            let app = lab.start_flatpak(&env, WATCHER, &[&sandbox.to_string()]);
            lab.write("ps.txt", &listing(pid_of(&app.process), sandbox));
            let held = (!crashed).then_some(app);
            let result = block_on(stop_all_with(held, env));
            assert!(result.is_ok(), "crashed: {crashed}");
            assert_eq!(lab.log("sandbox.log"), "term\n", "crashed: {crashed}");
            assert_eq!(lab.log("records.json"), "[]", "crashed: {crashed}");
        }
    }

    // An ordinary app is started through `systemd-run --scope` in a scope named for
    // the launch, and that is the scope the close stops.
    #[test]
    fn a_command_starts_in_its_scope_and_is_closed_through_it() {
        let lab = Lab::new();
        let log = lab.path("app.log");
        let command = format!(
            "trap 'echo term >> {0}; exit 0' TERM; touch {0}.ready; while :; do sleep 0.05; done",
            log.display()
        );
        let env = lab.env(3000);
        let app = start_with(&Action::Command(command), &env).unwrap();
        lab.pids.borrow_mut().push(pid_of(&app.process));
        wait_for(&lab.path("app.log.ready"));

        let scope = app.scope.clone().unwrap();
        assert_eq!(scope, format!("{}.scope", app.id));
        let started = lab.log("systemd-run.log");
        let expected = format!("--user --scope --quiet --collect --unit={} --", app.id);
        assert!(started.contains(&expected), "{started}");

        lab.write("units.txt", &format!("{scope} loaded active running\n"));
        lab.write("stop_term_pid", &pid_of(&app.process).to_string());
        let result = block_on(stop_all_with(Some(app), env));
        assert!(result.is_ok());
        assert_eq!(lab.log("app.log"), "term\n");
        assert!(lab
            .log("systemctl.log")
            .contains(&format!("--user stop {scope}")));
    }

    /// Closes a stubborn app whose SIGTERM an earlier close already sent, with `ps`
    /// listing it as `listed`; returns the result, with nothing signalled twice.
    fn close_termed_record(lab: &Lab, listed: impl Fn(u32) -> String) -> Result<(), StopError> {
        let pid = lab.spawn(STUBBORN, "app.log", &[]);
        let record = FlatpakApp {
            app: APP.into(),
            pid,
            start_time: proc_stat(pid).unwrap().start_time,
            termed: true,
            kill_attempts: 0,
        };
        let env = lab.env(500);
        save_flatpaks(&env.records, &[record]);
        lab.write("ps.txt", &listed(pid));
        let result = block_on(stop_all_with(None, env));
        assert_eq!(lab.log("app.log"), "", "no second SIGTERM");
        result
    }

    // A record file that is missing, garbage or unreadable loads as no apps, not a panic.
    #[test]
    fn an_unusable_record_file_loads_as_empty() {
        let lab = Lab::new();
        let file = lab.path("records.json");
        assert!(load_flatpaks(&file).is_empty(), "missing");
        lab.write("records.json", "{ not json");
        assert!(load_flatpaks(&file).is_empty(), "garbage");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(load_flatpaks(&file).is_empty(), "unreadable");
    }

    // A record an earlier close already SIGTERMed is not held up waiting for the
    // sandbox to be ready, and `flatpak kill` cannot reach an instance that is not
    // ready, so the recorded process gets the SIGKILL.
    #[test]
    fn a_termed_record_with_a_not_ready_instance_is_sigkilled() {
        let lab = Lab::new();
        let result = close_termed_record(&lab, |pid| listing(pid, 0));
        assert!(result.is_ok(), "the SIGKILL removed it");
        assert!(!lab.path("flatpak-kill.log").exists());
    }

    // With the instance ready, `flatpak kill` is the way to remove it.
    #[test]
    fn a_termed_record_with_a_ready_instance_gets_flatpak_kill() {
        let lab = Lab::new();
        // The stub's `flatpak kill` removes nothing, so the app stays: stuck.
        let result = close_termed_record(&lab, |pid| listing(pid, pid));
        assert!(matches!(result, Err(StopError::Timeout)));
        assert_eq!(lab.log("flatpak-kill.log"), "1234567\n");
    }

    /// `units.txt` listing [`SCOPE`] as running.
    fn list_scope(lab: &Lab) {
        lab.write("units.txt", &format!("{SCOPE} loaded active running\n"));
    }

    // A `systemctl stop` that fails leaves the scope to a SIGKILL by name. The stub's
    // `kill` removes the scope from `units.txt` only when told to, so the listing after
    // the kill decides the result.
    #[test]
    fn a_failed_stop_is_followed_by_a_sigkill_of_the_scope() {
        let lab = Lab::new();
        list_scope(&lab);
        lab.write("stop_fail", "");
        lab.write("kill_clears", "");
        let result = block_on(stop_all_with(None, lab.env(3000)));
        assert!(result.is_ok(), "the scope is gone after the SIGKILL");
        let calls = lab.log("systemctl.log");
        assert!(calls.contains(&format!("--user stop {SCOPE}")), "{calls}");
        assert!(
            calls.contains(&format!("--user kill --signal=SIGKILL {SCOPE}")),
            "{calls}"
        );
    }

    #[test]
    fn a_scope_that_outlives_the_sigkill_is_a_timeout() {
        let lab = Lab::new();
        list_scope(&lab);
        lab.write("stop_fail", "");
        let result = block_on(stop_all_with(None, lab.env(3000)));
        assert!(matches!(result, Err(StopError::Timeout)));
        let calls = lab.log("systemctl.log");
        assert!(
            calls.contains(&format!("--user kill --signal=SIGKILL {SCOPE}")),
            "{calls}"
        );
    }

    // A `systemctl stop` that does not return is cut off at the time limit, and the
    // scope is killed then.
    #[test]
    fn a_hanging_stop_is_cut_off_and_the_scope_killed() {
        let lab = Lab::new();
        list_scope(&lab);
        lab.write("stop_hang", "");
        lab.write("kill_clears", "");
        let started = Instant::now();
        let result = block_on(stop_all_with(None, lab.env(300)));
        assert!(result.is_ok());
        assert!(started.elapsed() < Duration::from_secs(2), "not waited out");
        let calls = lab.log("systemctl.log");
        assert!(
            calls.contains(&format!("--user kill --signal=SIGKILL {SCOPE}")),
            "{calls}"
        );
    }

    #[test]
    fn a_stop_that_succeeds_sends_no_sigkill() {
        let lab = Lab::new();
        list_scope(&lab);
        let result = block_on(stop_all_with(None, lab.env(3000)));
        assert!(result.is_ok());
        assert!(!lab.log("systemctl.log").contains("kill"));
    }

    /// A Flatpak record already SIGTERMed, whose instance `flatpak ps` lists as ready
    /// and which the stub's `flatpak kill` does not remove: stuck.
    fn stuck_record(lab: &Lab, app: &str, kill_attempts: u32) -> FlatpakApp {
        let pid = lab.spawn(STUBBORN, &format!("{app}.log"), &[]);
        FlatpakApp {
            app: app.into(),
            pid,
            start_time: proc_stat(pid).unwrap().start_time,
            termed: true,
            kill_attempts,
        }
    }

    /// One `flatpak ps` line for `record`, as [`listing`] does.
    fn listed(instance: u32, record: &FlatpakApp) -> String {
        format!(
            "{instance} {pid} {pid} {app}\n",
            pid = record.pid,
            app = record.app
        )
    }

    // The close after `MAX_KILL_ATTEMPTS - 1` failed kills makes the last attempt, and
    // when that fails too the launcher gives up and stops tracking the app.
    #[test]
    fn the_last_failed_kill_gives_up_and_forgets_the_app() {
        let lab = Lab::new();
        let record = stuck_record(&lab, APP, MAX_KILL_ATTEMPTS - 1);
        lab.write("ps.txt", &listed(1234567, &record));
        let env = lab.env(500);
        save_flatpaks(&env.records, &[record]);
        let result = block_on(stop_all_with(None, env));
        match result {
            Err(StopError::GaveUp {
                apps,
                others_still_running,
            }) => {
                assert_eq!(apps, [APP]);
                assert!(!others_still_running, "nothing else was left");
            }
            _ => panic!("expected the launcher to give up"),
        }
        assert_eq!(lab.log("records.json"), "[]");
    }

    // Giving up on one app does not hide that another is still running: both facts
    // reach the user, and the second app stays tracked for the next close.
    #[test]
    fn giving_up_on_one_app_reports_a_second_stuck_one() {
        let lab = Lab::new();
        let first = stuck_record(&lab, APP, MAX_KILL_ATTEMPTS - 1);
        let second = stuck_record(&lab, OTHER_APP, 0);
        lab.write(
            "ps.txt",
            &(listed(1234567, &first) + &listed(7654321, &second)),
        );
        let env = lab.env(500);
        save_flatpaks(&env.records, &[first, second]);
        let result = block_on(stop_all_with(None, env));
        match result {
            Err(StopError::GaveUp {
                apps,
                others_still_running,
            }) => {
                assert_eq!(apps, [APP]);
                assert!(others_still_running, "the second app is still running");
            }
            _ => panic!("expected the launcher to give up"),
        }
        let kept = load_flatpaks(&lab.path("records.json"));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].app, OTHER_APP);
        assert_eq!(kept[0].kill_attempts, 1);
    }

    // A scope that will not go counts as something else still running, too.
    #[test]
    fn giving_up_on_an_app_reports_a_scope_that_will_not_go() {
        let lab = Lab::new();
        let record = stuck_record(&lab, APP, MAX_KILL_ATTEMPTS - 1);
        lab.write("ps.txt", &listed(1234567, &record));
        list_scope(&lab);
        lab.write("stop_fail", "");
        let env = lab.env(500);
        save_flatpaks(&env.records, &[record]);
        let result = block_on(stop_all_with(None, env));
        assert!(matches!(
            result,
            Err(StopError::GaveUp {
                others_still_running: true,
                ..
            })
        ));
    }

    // Item 2: a recycled pid is never signalled.
    #[test]
    fn a_record_whose_pid_was_reused_does_not_signal() {
        let lab = Lab::new();
        let pid = lab.spawn(POLITE, "app.log", &[]);
        let start_time = proc_stat(pid).unwrap().start_time;
        let record = |start_time| FlatpakApp {
            app: APP.into(),
            pid,
            start_time,
            termed: false,
            kill_attempts: 0,
        };
        assert!(!record(start_time + 1).signal(libc::SIGTERM));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(lab.log("app.log"), "", "the other process was left alone");
        assert!(record(start_time).signal(libc::SIGTERM));
        wait_until_logged(&lab, "app.log", "term\n");
    }

    fn wait_until_logged(lab: &Lab, log: &str, expected: &str) {
        for _ in 0..300 {
            if lab.log(log) == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lab.log(log), expected);
    }

    /// A record for a launch whose process has since exited.
    fn exited_launch(lab: &Lab) -> FlatpakApp {
        let pid = lab.spawn(POLITE, "launch.log", &[]);
        let record = FlatpakApp {
            app: APP.into(),
            pid,
            start_time: proc_stat(pid).unwrap().start_time,
            termed: false,
            kill_attempts: 0,
        };
        // SAFETY: the helper just started above.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        for _ in 0..300 {
            if pid_gone(pid) {
                return record;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the launch process did not exit");
    }

    // Item 4: another instance of the app, started before this launch, is not this
    // launch's leftover.
    #[test]
    fn an_older_instance_of_the_app_is_not_an_early_exit() {
        let lab = Lab::new();
        let older = lab.spawn(POLITE, "older.log", &[]);
        std::thread::sleep(Duration::from_millis(60));
        let record = exited_launch(&lab);
        lab.write("ps.txt", &listing(older, older));
        let env = lab.env(500);
        let warned = block_on(early_exit(&record, &env, Duration::from_millis(1500)));
        assert!(!warned);
    }

    #[test]
    fn an_instance_started_by_the_launch_after_its_process_exits_is_reported() {
        let lab = Lab::new();
        let record = exited_launch(&lab);
        // What a `flatpak run` that forks rather than execs would leave behind.
        let leftover = lab.spawn(POLITE, "leftover.log", &[]);
        lab.write("ps.txt", &listing(leftover, leftover));
        let env = lab.env(500);
        let warned = block_on(early_exit(&record, &env, Duration::from_millis(1500)));
        assert!(warned);
    }

    #[test]
    fn another_app_listed_is_not_an_early_exit() {
        let lab = Lab::new();
        let record = exited_launch(&lab);
        let other = lab.spawn(POLITE, "other.log", &[]);
        lab.write("ps.txt", &format!("1 {other} {other} org.example.Other\n"));
        let env = lab.env(500);
        let warned = block_on(early_exit(&record, &env, Duration::from_millis(1500)));
        assert!(!warned);
    }

    // A close that begins before the app registered with systemd: the launcher
    // signals the app's own process, once, and still stops its scope afterwards.
    #[test]
    fn a_close_before_the_scope_registers_still_closes_the_app() {
        let lab = Lab::new();
        let app = lab.launched_scoped("vextheater-app-t-0.scope", POLITE, "app.log");
        let pid = pid_of(&app.process);
        let result = block_on(stop_all_with(Some(app), lab.env(3000)));
        assert!(result.is_ok());
        assert!(pid_gone(pid));
        assert_eq!(lab.log("app.log"), "term\n");
        let calls = std::fs::read_to_string(lab.path("systemctl.log")).unwrap();
        assert!(calls.contains("--user stop vextheater-app-t-0.scope"));
    }

    // Once registered, systemd delivers the SIGTERM; the launcher sends none itself.
    #[test]
    fn a_registered_scope_gets_its_sigterm_from_systemctl_only() {
        let lab = Lab::new();
        let app = lab.launched_scoped("vextheater-app-t-0.scope", POLITE, "app.log");
        lab.write(
            "units.txt",
            "vextheater-app-t-0.scope loaded active running\n",
        );
        lab.write("stop_term_pid", &pid_of(&app.process).to_string());
        let result = block_on(stop_all_with(Some(app), lab.env(3000)));
        assert!(result.is_ok());
        assert_eq!(lab.log("app.log"), "term\n");
    }

    // Scopes that cannot be listed: nothing is signalled and the app is handed back.
    #[test]
    fn an_unlistable_scope_set_signals_nothing_and_returns_the_app() {
        let lab = Lab::new();
        let app = lab.launched_scoped("vextheater-app-t-0.scope", POLITE, "app.log");
        lab.write("list_fail", "");
        let result = block_on(stop_all_with(Some(app), lab.env(3000)));
        assert!(matches!(result, Err(StopError::Unknown(Some(_)))));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(lab.log("app.log"), "");
    }
}
