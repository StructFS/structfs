//! `fw`: the Featherweight Isotope runtime CLI.
//!
//! - `fw shell` runs the built-in demo assembly: an interactive shell
//!   block wired to kv, echo, and logger service blocks.
//! - `fw run <assembly.(json|yaml)>` instantiates an assembly definition
//!   and waits for its public block to finish.
//! - `fw restore DIR ID` restores a checkpoint another `fw` wrote.
//! - `fw ctl SOCKET read|write` drives a running `fw`'s management store
//!   through its `--control SOCKET` (`featherweight::control`).
//!
//! Recording, replay, seek, determinism, and the session log are
//! orthogonal flags accepted before or after the subcommand.
//!
//! An assembly that imports `$net` gets the network
//! (`featherweight::network`); `-p/--publish` and `--allow-connect` say
//! what it may reach on the host, and `--memory-limit` sets the wasm
//! linear-memory limit (an undeclared block's grant, a declared one's
//! ceiling).
//!
//! SIGTERM, SIGINT and SIGHUP stop the assembly gracefully, forcibly only
//! once `--stop-timeout` has passed; SIGQUIT exits at once
//! ([`exit_on_signals`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use featherweight::network::{self, ConnectRule, NetworkGrant, Publication};
use featherweight_runtime::{
    host_store, register_builtins, AssemblyDef, CoreWasmEngine, Determinism, Runtime,
    RuntimeConfig, SessionEntry, TranscriptMode, TranscriptProvider,
};
use structfs_json_store::{JsonlFileBacking, LogStore};

mod check;

/// `fw check` takes --seed and --memory-limit; every other run flag
/// shapes a run it does not make, so it is refused rather than ignored.
fn check_only(cli: &Cli) {
    let modes = &cli.modes;
    let given = [
        (modes.record.is_some(), "--record"),
        (modes.replay.is_some(), "--replay"),
        (modes.seek.is_some(), "--seek"),
        (modes.sim.is_some(), "--sim"),
        (modes.session.is_some(), "--session"),
        (cli.checkpoints.is_some(), "--checkpoints"),
        (cli.control.is_some(), "--control"),
        (cli.verify_pages, "--verify-pages"),
        (cli.checkpoint_quota.is_some(), "--checkpoint-quota"),
        (cli.transcripts.is_some(), "--transcripts"),
        (!cli.grants.publish.is_empty(), "--publish"),
        (!cli.grants.allow_connect.is_empty(), "--allow-connect"),
    ];
    if let Some((_, flag)) = given.iter().find(|(given, _)| *given) {
        usage_error(format!(
            "fw check takes --seed and --memory-limit only; {flag} does not apply"
        ));
    }
}

/// The demo: a shell as the public block, with services wired in, and the
/// management store it runs through at `/ctx/manage` (its own instance at
/// `/ctx/manage/instances/self`; the demo's blocks are run-driven, so
/// holds on it are `conflict`, but instances it spawns there of
/// turn-driven blocks can be paused, stepped and checkpointed).
const DEMO_ASSEMBLY: &str = r#"
assembly: fw-demo
version: "0.1.0"

imports:
  manage: "the management store fw runs the demo through"

blocks:
  shell:
    artifact: builtin:shell
    stdio: host
    spawn: true
    env:
      DEMO: "1"
    args: ["shell"]
  kv: builtin:kv
  echo: builtin:echo
  logs: builtin:logger

public: shell

wiring:
  - "shell:/services/kv -> kv"
  - "shell:/services/echo -> echo"
  - "shell:/services/logs -> logs"
  - "shell:/ctx/manage -> $manage"

config:
  shell:
    prompt: "iso> "

failure:
  kv: isolate
"#;

#[derive(Parser)]
#[command(
    name = "fw",
    version,
    about = "The Featherweight Isotope runtime",
    arg_required_else_help = true,
    after_help = "The transcript, determinism and session flags are orthogonal and mix freely."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    modes: Modes,
    #[command(flatten)]
    grants: Grants,
    /// How long a graceful stop may take, in seconds (default 10, like
    /// `docker stop`): SIGTERM, SIGINT or SIGHUP asks the assembly to stop
    /// (blocks read `iso/shutdown/requested` true) and `fw` exits with the
    /// public block's code; once SECS have passed the assembly is stopped
    /// forcibly and `fw` dies of the signal. Repeating the signal never
    /// escalates; SIGQUIT exits at once. Unix only; a value too large to
    /// reach means no deadline.
    #[arg(long, value_name = "SECS", default_value_t = 10, global = true)]
    stop_timeout: u64,
    /// Run the assembly through a management store (Isotope spec 16): an
    /// assembly that imports `$manage` is wired to it, so its blocks can
    /// checkpoint their own instance (`instances/self/checkpoints`). The
    /// run's ids continue past the highest id in DIR (whose checkpoints it
    /// does not read); when the run ends, every checkpoint taken is
    /// written to DIR with its pages and blobs, for `fw restore` to read in
    /// another process, and failed captures are reported (one a --control
    /// client takes is written as soon as it is taken). Nothing in DIR
    /// is ever overwritten: a file holding another checkpoint under an id
    /// is an error naming it. One writer per DIR: an `fw` writing to DIR
    /// (`run` or `restore`) holds an exclusive lock on DIR/.lock from
    /// start-up, and a second one refuses at once (exit 2). (Unix only.)
    #[arg(long, value_name = "DIR", global = true)]
    checkpoints: Option<PathBuf>,
    /// With --checkpoints or `fw restore`: verification mode (Isotope spec
    /// 16): every capture also hashes every page and fails when a block's
    /// `written_pages` hint omitted one that changed. O(memory) per capture.
    #[arg(long, global = true)]
    verify_pages: bool,
    /// With --checkpoints or `fw restore`: the most bytes the management
    /// store's pages, blobs and checkpoint values may hold together (held
    /// in memory), BYTES or with a K, M or G suffix. Past it a checkpoint
    /// or an item write is refused. Default: 4 times --memory-limit when
    /// given, else 1 GiB (checkpoints share the pages they have in common,
    /// so 4 memories' worth holds many checkpoints of a mostly unchanged
    /// memory, without reaching far past what the blocks hold anyway).
    #[arg(long, value_name = "BYTES", value_parser = network::parse_bytes, global = true)]
    checkpoint_quota: Option<usize>,
    /// Serve the run's management store (Isotope spec 16) on a Unix-domain
    /// socket at SOCKET, so another process can drive the instance while
    /// it runs: release a --pause (`paused false`), step, set breakpoints,
    /// take checkpoints (written to --checkpoints DIR as each is taken, when
    /// given) and observe, with `fw ctl SOCKET read|write`. The socket is
    /// created mode 0600 and removed when `fw` exits; a SOCKET that exists
    /// is refused (exit 2). The protocol is one JSON request per line, one
    /// reply per line (the `featherweight::control` module). Unix only: a
    /// usage error elsewhere.
    #[arg(long, value_name = "SOCKET", global = true)]
    control: Option<PathBuf>,
    /// The recording a restore's `replay` reads (Isotope spec 16,
    /// *Restoring*): a name there is a transcript key of the recording in
    /// DIR (`assembly/block`, or `assembly/block#2` for a later instance),
    /// as `--record DIR` wrote it, so a fork can replay from its
    /// checkpoint to an `until` (`write instances {"from": …, "replay":
    /// {"app/web": {"transcript": "app/web", "until": {…}}}}` through
    /// --control). For `fw run`, the default is the run's own --record,
    /// --seek or --replay DIR; a recording still being written is read as
    /// far as it has been written when the restore opens it, so a
    /// checkpoint or `until` past that is `conflict` until the run writes
    /// it (retry). `fw restore` has no default (its --record is a fresh
    /// recording of its own): name the original run's recording here. Only
    /// where something can issue a restore: with --control, in `fw shell`,
    /// or for an assembly that imports $manage.
    #[arg(long, value_name = "DIR", global = true)]
    transcripts: Option<PathBuf>,
}

/// The management store's quota without --checkpoint-quota or
/// --memory-limit: 1 GiB.
const DEFAULT_CHECKPOINT_QUOTA: u64 = 1 << 30;

/// The quota with --memory-limit: this many memory limits. Checkpoints of
/// one instance share every page they have in common (incremental
/// captures name the pages already stored), so a few memories' worth
/// holds many checkpoints of a mostly unchanged memory.
const CHECKPOINT_QUOTA_MEMORIES: u64 = 4;

impl Cli {
    /// Whether the run goes through a management store: with
    /// --checkpoints or --control, and always for `fw restore` and `fw
    /// shell` (whose shell is wired to it at `/ctx/manage`).
    fn managed(&self) -> bool {
        self.checkpoints.is_some()
            || self.control.is_some()
            || matches!(self.command, Command::Restore { .. } | Command::Shell)
    }

    /// The recording the management store's restores read transcripts
    /// from: --transcripts, else (for `fw run` alone, whose recording is
    /// the run's) its own --record, --seek or --replay DIR.
    fn transcripts(&self) -> Option<&PathBuf> {
        let modes = &self.modes;
        let own = || match self.command {
            Command::Run { .. } => modes
                .record
                .as_ref()
                .or(modes.seek.as_ref())
                .or(modes.replay.as_ref()),
            _ => None,
        };
        self.transcripts.as_ref().or_else(own)
    }

    /// Whether anything can write `instances` of the run's management
    /// store, so issue a restore: a --control client, the demo shell, or
    /// a block of an assembly that imports `$manage`.
    fn restores(&self, def: &AssemblyDef) -> bool {
        self.control.is_some()
            || matches!(self.command, Command::Shell)
            || def.imports.contains_key(MANAGE_IMPORT)
    }

    /// The management store's quota: --checkpoint-quota, else
    /// [`CHECKPOINT_QUOTA_MEMORIES`] times --memory-limit, else
    /// [`DEFAULT_CHECKPOINT_QUOTA`].
    fn checkpoint_quota(&self) -> u64 {
        match (self.checkpoint_quota, self.grants.memory_limit) {
            (Some(bytes), _) => bytes as u64,
            (None, Some(limit)) => (limit as u64).saturating_mul(CHECKPOINT_QUOTA_MEMORIES),
            (None, None) => DEFAULT_CHECKPOINT_QUOTA,
        }
    }
}

#[derive(Args)]
struct Grants {
    /// Publish a block's TCP port on the host, for an assembly that
    /// imports $net. ADDR (an IP literal; localhost is 127.0.0.1) defaults
    /// to 127.0.0.1, BLOCK (a path from the top assembly: web, svc/web) to
    /// the public block. Repeatable. Refused with --replay, which runs with
    /// the network unmounted.
    #[arg(
        short = 'p',
        long = "publish",
        value_name = "[BLOCK=][ADDR:]HOST_PORT:GUEST_PORT",
        global = true,
        conflicts_with = "replay"
    )]
    publish: Vec<Publication>,

    /// Allow outbound host connections matching HOST:PORT (either part
    /// `*`; HOST a name, `*.example.com`, an address or a CIDR network),
    /// for every block granted $net or only BLOCK. Wildcards reach only
    /// globally routable addresses; private ranges need a name, address or
    /// network rule; link-local, metadata and multicast addresses a rule
    /// naming the address. Repeatable; without any, blocks reach only each
    /// other. The host's loopback is never reachable. Refused with
    /// --replay, which runs with the network unmounted.
    #[arg(
        long = "allow-connect",
        value_name = "[BLOCK=]HOST:PORT",
        global = true,
        conflicts_with = "replay"
    )]
    allow_connect: Vec<ConnectRule>,

    /// Each wasm block's linear-memory limit: BYTES, or with a K, M or G
    /// suffix (powers of 1024). A block declaring nothing gets this limit;
    /// a block declaring `memory.max` gets its need when within it, and is
    /// refused otherwise. Without the flag: 64 MiB undeclared, declared
    /// needs up to 4 GiB.
    #[arg(long, value_name = "BYTES", value_parser = network::parse_bytes, global = true)]
    memory_limit: Option<usize>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the demo assembly (an interactive shell wired to kv, echo, logs).
    Shell,
    /// Run an assembly definition (JSON or YAML) until its public block ends.
    Run {
        /// The assembly definition file.
        assembly: PathBuf,
    },
    /// Restore a checkpoint `fw run --checkpoints DIR` wrote (Isotope spec
    /// 16) as a fresh instance, run it until its public block ends, and
    /// exit with its code. Needs nothing but DIR: the definition and the
    /// artifacts travel with the checkpoint. With --checkpoints, the
    /// checkpoints the restored run takes are written there too.
    Restore {
        /// The directory the checkpoint was written to.
        dir: PathBuf,
        /// The checkpoint's id there.
        checkpoint: u64,
        /// Accept an effect the checkpoint lists (a mount its blocks wrote
        /// through); a checkpoint listing one is refused without it.
        /// Repeatable.
        #[arg(long, value_name = "MOUNT")]
        accept: Vec<String>,
        /// Inspect the checkpoint instead of running it (spec 16,
        /// *Inspecting the past: forks*): restore it held, read PATH on
        /// BLOCK's observation path (`observe/PATH`, an unrecorded
        /// observation turn, rolled back), print one JSON line per read —
        /// `{"path", "value"}`, `{"path", "present": false}` when absent,
        /// or `{"path", "error"}` (exit 1) — and release it: shut down
        /// held, the fork runs nothing. BLOCK (a path from the top
        /// assembly) defaults to the public block; PATH is not empty.
        /// Repeatable; reads run in order. A stopping signal ends the
        /// reads at once.
        /// An inspection takes no checkpoints, so --checkpoints is refused
        /// with it.
        #[arg(long, value_name = "[BLOCK=]PATH", conflicts_with = "checkpoints")]
        observe: Vec<String>,
    },
    /// Conformance checks of your own guest (Isotope spec 16,
    /// *Conformance*). Takes --seed (default 0) and --memory-limit; the
    /// other run flags do not apply.
    #[command(subcommand)]
    Check(check::Check),
    /// Read or write a path of a running fw's management store through
    /// its --control SOCKET (Isotope spec 16, *The Management Store*):
    /// paths are the store's (`instances/outstanding/0/paused`,
    /// `instances/outstanding/0/blocks/<b>/breakpoints`, …). A read prints
    /// the value as one JSON line (a Value JSON v1 document when plain JSON
    /// cannot carry it), nothing when absent; a write prints the path it
    /// answered. A refusal, or no reply within --timeout, prints why and
    /// exits 1. It runs nothing, so the run flags are refused with it.
    Ctl {
        /// How long to wait for the reply, in seconds; 0 waits as long as
        /// it takes. Giving up closes the connection, which abandons the
        /// operation. By default a read waits 30 s (pass 0 for a parked
        /// read such as `…/wait`) and a write as long as it takes, since a
        /// capture, a step or a pause can take long and giving up would
        /// abandon it.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// The control socket (`--control SOCKET` of the fw to drive).
        socket: PathBuf,
        #[command(subcommand)]
        op: CtlOp,
    },
}

#[derive(Subcommand)]
enum CtlOp {
    /// Read PATH.
    Read {
        /// The path, in the management store.
        path: String,
    },
    /// Write VALUE to PATH.
    Write {
        /// The path, in the management store.
        path: String,
        /// The value: JSON (`false`, `{"at": 2000}`, `null` to delete), or
        /// a Value JSON v1 document (`["structfs-value", 1, …]`).
        value: String,
    },
}

#[derive(Args)]
struct Modes {
    /// Write each block's boundary answers as a transcript in DIR (and a
    /// session log to DIR/session.jsonl).
    #[arg(long, value_name = "DIR", global = true, conflicts_with_all = ["replay", "seek"])]
    record: Option<PathBuf>,

    /// With --record: keep each effect write's payload on the transcript,
    /// for inspection — stdout, logs, responses, and every path whose
    /// store declares `class: effect` (by default only its digest). Replay
    /// ignores kept payloads.
    #[arg(long, global = true, requires = "record")]
    record_effects: bool,

    /// Answer every boundary operation from the transcripts in DIR; the
    /// live world is never consulted.
    #[arg(long, value_name = "DIR", global = true, conflicts_with = "seek")]
    replay: Option<PathBuf>,

    /// Replay the transcripts in DIR, then hand off to live execution.
    /// Refused if the replayed prefix wrote to a wired peer (that state
    /// would be missing live); with --seed, sources fast-forward so the run
    /// continues exactly where a straight seeded run would be.
    #[arg(long, value_name = "DIR", global = true)]
    seek: Option<PathBuf>,

    /// With --seek: stop the replay at SEQ on DIR/session.jsonl's timeline,
    /// or, as BLOCK@N, where the turn-driven block keyed BLOCK (its
    /// transcript key, `assembly/block`) first reaches stamp N in its
    /// primary unit (spec 16); as BLOCK@UNIT=N, where it first stands with
    /// its counter in UNIT (a declared unit, or `time`) at N or past it.
    /// BLOCK is what precedes the last `@`, UNIT what precedes the first
    /// `=` after it. Every other block stops where the session log puts it
    /// then.
    #[arg(
        long,
        value_name = "SEQ|BLOCK@N|BLOCK@UNIT=N",
        global = true,
        requires = "seek"
    )]
    at: Option<String>,

    /// With --at BLOCK@N: hold the instance at the landing point instead of
    /// handing off, until a client of --control SOCKET releases it
    /// (`fw ctl SOCKET write instances/outstanding/0/paused false`) or
    /// steps it. Needs --control: nothing else could release it.
    #[arg(long, global = true, requires = "at")]
    pause: bool,

    /// Deterministic sources: seeded entropy and a virtual clock, so two
    /// runs with one seed see the same inputs (blocks still run in
    /// parallel at full speed).
    #[arg(long, value_name = "N", global = true, conflicts_with = "sim")]
    seed: Option<u64>,

    /// Full simulation: --seed plus the deterministic scheduler — cross-block
    /// interleaving is drawn from the seed too, racy assemblies become one
    /// reproducible run per seed, and deadlocks are detected and shut down
    /// loudly; blocks run one at a time.
    #[arg(long, value_name = "N", global = true)]
    sim: Option<u64>,

    /// Forensics: an assembly-wide, arrival-order log of every block's
    /// boundary operations — works live, recording, or replaying.
    #[arg(long, value_name = "FILE", global = true)]
    session: Option<PathBuf>,
}

/// Exit with `code`, never leaving the user's terminal raw: a block that
/// set `iso/console/tty/mode` raw restores it when its run ends, and this
/// catches whatever did not end before the process does. A run SIGQUIT
/// ended dies of it ([`die_of`]), however it got here.
fn exit(code: i32) -> ! {
    flush_output();
    drain_signal_log(SIGNAL_LOG_AT_EXIT);
    featherweight_runtime::restore_host_terminal();
    remove_control_socket();
    if let Some(signal) = quit_received() {
        die_of(signal);
    }
    std::process::exit(code);
}

/// End the process as [`exit`] does, then die of `signal` ([`die_of`]):
/// a stop the deadline forced ends as the signal would have, so a shell,
/// `make` or a supervisor sees the process killed by it.
fn exit_of_signal(signal: i32) -> ! {
    flush_output();
    drain_signal_log(SIGNAL_LOG_AT_EXIT);
    featherweight_runtime::restore_host_terminal();
    remove_control_socket();
    die_of(signal);
}

/// The `--control` socket this process created, once it has.
#[cfg(unix)]
static CONTROL_SOCKET: std::sync::OnceLock<featherweight::control::SocketFile> =
    std::sync::OnceLock::new();

/// Remove the `--control` socket, if this process created one and it is
/// still there: every way `fw` ends goes through here ([`exit`],
/// [`exit_of_signal`], `die_now`, and the panic hook `main` installs for
/// a panic that ends the process) but SIGKILL, which nothing can catch.
fn remove_control_socket() {
    #[cfg(unix)]
    if let Some(file) = CONTROL_SOCKET.get() {
        file.remove();
    }
}

/// How long [`exit`] waits for the signal thread's lines still unwritten
/// (each waits at most a second for the blocks' output, already flushed
/// by then).
const SIGNAL_LOG_AT_EXIT: Duration = Duration::from_secs(3);

/// How long the assembly has to shut down once its public block ended by
/// itself.
const UNSIGNALLED_SHUTDOWN: Duration = Duration::from_secs(5);

/// The least time the rest of the assembly gets to shut down once the
/// public block ended within a signalled stop, even at the deadline — so
/// a block's clean end is not reported unclean only for lack of time. It
/// stays well inside the watchdog's grace past the deadline.
const MIN_REST_SHUTDOWN: Duration = Duration::from_secs(1);

/// Test hook (`tests/signals.rs`): with `FW_TEST_STALL_FORCED_STOP` set,
/// the run never exits after a forced stop, as a run stuck past the
/// deadline would not — so the watchdog is what ends the process.
fn stall_forced_stop_for_tests() {
    if std::env::var_os("FW_TEST_STALL_FORCED_STOP").is_some() {
        loop {
            std::thread::park();
        }
    }
}

/// Write a diagnostic to stderr, never panicking: a closed pipe or a
/// vanished terminal (EPIPE, EIO) must not take down the thread that
/// writes it — least of all the signal thread.
fn log(line: impl std::fmt::Display) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// A graceful stop a signal asked for: the signal, and the deadline past
/// which the assembly is stopped forcibly (`None`: a stop timeout too
/// large to reach, so never).
#[derive(Clone, Copy, Debug)]
struct Stopping {
    signal: i32,
    deadline: Option<std::time::Instant>,
}

/// What the signal thread and the run share about stopping. Without unix
/// signals (`exit_on_signals` does nothing) no stop ever begins, so the
/// fields are only written there.
#[cfg_attr(not(unix), allow(dead_code))]
struct StopControl {
    /// While a run can be stopped gracefully: its stop timeout, and where
    /// to tell it the stop has begun.
    armed: Option<(Duration, tokio::sync::watch::Sender<Option<Stopping>>)>,
    /// The stop under way, once the first stopping signal arrived.
    stopping: Option<Stopping>,
}

/// Set once the run has finished and `fw` is on its way out with the
/// run's own outcome: the watchdog then stands down.
static RUN_FINISHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static STOP: std::sync::Mutex<StopControl> = std::sync::Mutex::new(StopControl {
    armed: None,
    stopping: None,
});

fn stop_control() -> std::sync::MutexGuard<'static, StopControl> {
    STOP.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// From here on, a stopping signal asks the run to stop gracefully within
/// `timeout`, through the returned receiver; before this, it ends `fw` at
/// once (there is no assembly yet to stop).
fn arm_graceful_stop(timeout: Duration) -> tokio::sync::watch::Receiver<Option<Stopping>> {
    let (sender, receiver) = tokio::sync::watch::channel(None);
    stop_control().armed = Some((timeout, sender));
    receiver
}

/// What a stopping signal did.
#[cfg(unix)]
enum StopStep {
    /// Nothing to stop yet: the caller ends the process.
    Unarmed,
    /// The first: a graceful stop began.
    Began(String),
    /// A repeat: it only says how long the stop has left.
    Repeated(String),
}

/// The first stopping signal begins a graceful stop; later ones only say
/// how long it has left. Each returns the line to log.
#[cfg(unix)]
fn begin_stop(signal: i32) -> StopStep {
    let mut control = stop_control();
    if control.stopping.is_some() || control.armed.is_some() {
        // Counted before the run can learn of the stop and exit.
        *signal_log_pending() += 1;
    }
    if let Some(stopping) = control.stopping {
        let left = match stopping.deadline {
            Some(deadline) => format!(
                "{} s left",
                deadline
                    .saturating_duration_since(featherweight_runtime::now())
                    .as_secs_f64()
                    .ceil()
            ),
            None => "no deadline".to_string(),
        };
        return StopStep::Repeated(format!(
            "fw: {}: already stopping, {left} (SIGQUIT exits now)",
            signal_name(signal),
        ));
    }
    let Some((timeout, sender)) = control.armed.as_ref() else {
        return StopStep::Unarmed;
    };
    let stopping = Stopping {
        signal,
        // On Tokio's clock, which the run sleeps on (`timeout_at`). A
        // timeout past what an Instant can hold never expires.
        deadline: featherweight_runtime::now().checked_add(*timeout),
    };
    let line = format!(
        "fw: {}: stopping, {} s to stop gracefully (SIGQUIT exits now)",
        signal_name(signal),
        timeout.as_secs()
    );
    sender.send_replace(Some(stopping));
    control.stopping = Some(stopping);
    StopStep::Began(line)
}

/// The signal thread's log lines not yet written. A line is counted before
/// the stop it reports is published to the run, so a run that ends because
/// of it finds it counted, and [`exit`] waits for it ([`drain_signal_log`]).
static SIGNAL_LOG_PENDING: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
static SIGNAL_LOG_DRAINED: std::sync::Condvar = std::sync::Condvar::new();

fn signal_log_pending() -> std::sync::MutexGuard<'static, usize> {
    SIGNAL_LOG_PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A signal log line written (or lost): one fewer to wait for.
#[cfg(unix)]
fn signal_line_done() {
    let mut pending = signal_log_pending();
    *pending = pending.saturating_sub(1);
    SIGNAL_LOG_DRAINED.notify_all();
}

/// Wait (at most `timeout`) for the signal log lines still to be written,
/// so `fw` never exits with its "stopping" line unsaid.
fn drain_signal_log(timeout: Duration) {
    let pending = signal_log_pending();
    let _ = SIGNAL_LOG_DRAINED.wait_timeout_while(pending, timeout, |pending| *pending > 0);
}

/// The signal thread's log lines: written by a thread of their own after
/// the blocks' output so far (waiting at most a second), not in the
/// middle of it — so the signal thread never waits on output, and a
/// SIGQUIT is served at once. Each line was counted when its signal was
/// handled ([`begin_stop`]) and is marked done once written.
#[cfg(unix)]
fn signal_logger() -> std::sync::mpsc::Sender<String> {
    let (sender, lines) = std::sync::mpsc::channel::<String>();
    // Test hook (`tests/signals.rs`): delay each line by this many
    // milliseconds, as a busy host might.
    let delay = std::env::var("FW_TEST_DELAY_SIGNAL_LOG")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis);
    let _ = std::thread::Builder::new()
        .name("fw-signal-log".into())
        .spawn(move || {
            for line in lines {
                if let Some(delay) = delay {
                    std::thread::sleep(delay);
                }
                featherweight_runtime::console::flush_host_output(Duration::from_secs(1));
                log(line);
                signal_line_done();
            }
        });
    sender
}

/// Blocks' standard output and error are written by a thread of their
/// own: let them finish (bounded, should nobody read them), so what `fw`
/// says next comes after them and nothing is lost at exit.
fn flush_output() {
    featherweight_runtime::console::flush_host_output(Duration::from_secs(5));
}

/// The signals that end `fw`: hang-up, interrupt, quit and terminate.
#[cfg(unix)]
const ENDING_SIGNALS: [i32; 4] = [
    signal_hook::consts::SIGHUP,
    signal_hook::consts::SIGINT,
    signal_hook::consts::SIGQUIT,
    signal_hook::consts::SIGTERM,
];

/// How long past a stop's deadline the run has to stop the assembly
/// forcibly and exit before the signal thread ends the process itself.
#[cfg(unix)]
const FORCED_STOP_GRACE: Duration = Duration::from_secs(5);

#[cfg(unix)]
fn signal_name(signal: i32) -> &'static str {
    match signal {
        signal_hook::consts::SIGHUP => "SIGHUP",
        signal_hook::consts::SIGINT => "SIGINT",
        signal_hook::consts::SIGQUIT => "SIGQUIT",
        signal_hook::consts::SIGTERM => "SIGTERM",
        _ => "signal",
    }
}

/// End the process at once: output flushed (briefly), the terminal
/// cooked, then death by `signal` ([`die_of`]).
#[cfg(unix)]
fn die_now(signal: i32) -> ! {
    featherweight_runtime::console::flush_host_output(Duration::from_secs(1));
    featherweight_runtime::restore_host_terminal();
    remove_control_socket();
    die_of(signal);
}

/// Catch [`ENDING_SIGNALS`].
///
/// - **SIGTERM, SIGINT and SIGHUP** ask the running assembly to stop
///   gracefully: every block reads `iso/shutdown/requested` true, and the
///   run exits as the public block does — with the code it declared at
///   `iso/shutdown/complete`. Only the deadline escalates: once
///   `--stop-timeout` has passed since the first such signal, the assembly
///   is stopped forcibly and `fw` dies of that signal. Later signals never
///   escalate (a supervisor resending SIGTERM must not turn a graceful
///   stop into a kill): each only logs how long the stop has left. Before
///   the run's assembly exists there is nothing to stop, and the signal
///   ends `fw` at once.
/// - **SIGQUIT** ends `fw` at once, as before: the escape hatch.
///
/// Ending at once flushes output briefly (1 s, as for a fatal panic): a
/// SIGHUP may come from a terminal that is gone, whose writes fail at
/// once, or from one nobody reads. Restoring the terminal never waits on
/// it (crossterm applies the saved mode at once, and a vanished terminal
/// refuses it), so the process always ends. Should the run not exit
/// within [`FORCED_STOP_GRACE`] of a stop's deadline, a watchdog ends the
/// process the same way.
///
/// A signal `fw` was started ignoring (`nohup`, or a non-interactive
/// shell's `&` for SIGINT and SIGQUIT) stays ignored: only signals whose
/// action is not `SIG_IGN` are caught.
///
/// A thread of its own waits for the signals, so a runtime whose workers
/// are all busy (or a run still being set up) is served all the same; the
/// handlers only wake it, and record a SIGQUIT ([`quit_received`]) for a
/// run that ends another way first. Without the handlers a signal would
/// end the process with the terminal left raw. The runtime keeps no
/// process-wide signal state of its own (`console::SIZE_POLL`): that is
/// the binary's to own.
#[cfg(unix)]
fn exit_on_signals() {
    let caught: Vec<i32> = ENDING_SIGNALS
        .into_iter()
        .filter(|signal| !ignored(*signal))
        .collect();
    if caught.is_empty() {
        return;
    }
    let Ok(mut signals) = signal_hook::iterator::Signals::new(&caught) else {
        // Not registered: the signals keep their default actions.
        return;
    };
    if caught.contains(&signal_hook::consts::SIGQUIT) {
        let received = QUIT.get_or_init(Arc::default);
        // The iterator handles the signal either way: this only records it.
        let _ = signal_hook::flag::register_usize(
            signal_hook::consts::SIGQUIT,
            received.clone(),
            signal_hook::consts::SIGQUIT as usize,
        );
    }
    let logger = signal_logger();
    let _ = std::thread::Builder::new()
        .name("fw-signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                // Nothing here may end the thread: an unforeseen panic in
                // one signal's handling leaves the next one served.
                let _ = std::panic::catch_unwind(|| {
                    if signal == signal_hook::consts::SIGQUIT {
                        die_now(signal);
                    }
                    match begin_stop(signal) {
                        StopStep::Unarmed => die_now(signal),
                        StopStep::Began(line) => {
                            watch_forced_stop();
                            line
                        }
                        StopStep::Repeated(line) => line,
                    }
                })
                .map(|line| {
                    // No logger thread: say it here, and count it done.
                    if let Err(unsent) = logger.send(line) {
                        log(unsent.0);
                        signal_line_done();
                    }
                });
            }
        });
}

/// The run stops the assembly forcibly at the stop's deadline and exits;
/// should it not, end the process [`FORCED_STOP_GRACE`] later — unless
/// the run has finished by then, exiting with its own outcome. No
/// deadline, no watchdog.
#[cfg(unix)]
fn watch_forced_stop() {
    let Some(Stopping {
        signal,
        deadline: Some(deadline),
    }) = stop_control().stopping
    else {
        return;
    };
    let Some(end) = deadline.checked_add(FORCED_STOP_GRACE) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("fw-stop-watchdog".into())
        .spawn(move || {
            std::thread::sleep(end.saturating_duration_since(featherweight_runtime::now()));
            if !RUN_FINISHED.load(std::sync::atomic::Ordering::SeqCst) {
                die_now(signal);
            }
        });
}

/// Whether `signal`'s action is `SIG_IGN` (inherited across exec).
#[cfg(unix)]
fn ignored(signal: i32) -> bool {
    // SAFETY: a null new action only reads the current one into `action`,
    // which is plain data the call fills in.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

/// Die of `signal` with its default action — so a shell, `make`, `xargs`
/// or `timeout` sees the process killed by it (and a shell loop stops on
/// Ctrl-C), and SIGQUIT dumps core where cores are enabled: the default
/// action is put back, the signal unblocked on this thread, and raised —
/// delivered before `raise` returns. Should the process outlive that, it
/// exits with the shell's status for the signal, 128 + its number.
#[cfg(unix)]
fn die_of(signal: i32) -> ! {
    // SAFETY: `signal` is one of ENDING_SIGNALS; the set is plain data
    // the calls fill in, and nothing else here touches memory.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(signal);
    }
    std::process::exit(128 + signal);
}

#[cfg(not(unix))]
fn die_of(signal: i32) -> ! {
    std::process::exit(128 + signal);
}

/// SIGQUIT's number once received (0 before), set by the signal handler
/// itself.
#[cfg(unix)]
static QUIT: std::sync::OnceLock<Arc<std::sync::atomic::AtomicUsize>> = std::sync::OnceLock::new();

/// SIGQUIT, if `fw` received it.
#[cfg(unix)]
fn quit_received() -> Option<i32> {
    let signal = QUIT.get()?.load(std::sync::atomic::Ordering::SeqCst);
    i32::try_from(signal).ok().filter(|signal| *signal != 0)
}

#[cfg(not(unix))]
fn exit_on_signals() {}

#[cfg(not(unix))]
fn quit_received() -> Option<i32> {
    None
}

/// Exit with a usage error (code 2).
fn usage_error(message: impl std::fmt::Display) -> ! {
    flush_output();
    featherweight_runtime::restore_host_terminal();
    log(format_args!("fw: {message}"));
    exit(2);
}

/// Exit with a run failure (code 1).
fn failure(message: impl std::fmt::Display) -> ! {
    flush_output();
    featherweight_runtime::restore_host_terminal();
    let message = message.to_string();
    log(format_args!("fw: {message}"));
    if let Some(hint) = memory_hint(&message) {
        log(format_args!("fw: {hint}"));
    }
    exit(1);
}

/// What admits a Block refused for declaring more memory than the ceiling
/// (`adapter::refused_need`): `--memory-limit` at least its need, or no
/// flag (whose ceiling is 4 GiB). Raising the flag raises the undeclared
/// grant too.
fn memory_hint(message: &str) -> Option<String> {
    let need = featherweight_runtime::adapter::refused_need(message)?;
    let omit = match need <= featherweight_runtime::adapter::DEFAULT_MEMORY_CEILING {
        true => ", or omit --memory-limit (without it a declared need is admitted up to 4 GiB)",
        false => "",
    };
    Some(format!(
        "pass --memory-limit {} or more{omit}; the flag is also what every block that declares \
         no memory.max gets",
        flag_bytes(need)
    ))
}

/// `bytes` as `--memory-limit` spells it: with the largest K, M or G
/// suffix (powers of 1024) that is exact, rounded up to whole MiB
/// otherwise, so the value admits `bytes`.
fn flag_bytes(bytes: usize) -> String {
    const UNITS: [(usize, &str); 3] = [(1 << 30, "G"), (1 << 20, "M"), (1 << 10, "K")];
    for (unit, suffix) in UNITS {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{}{suffix}", bytes / unit);
        }
    }
    if bytes < 1 << 20 {
        return bytes.to_string();
    }
    format!("{}M", bytes.div_ceil(1 << 20))
}

/// Per-block transcripts as stores: one JSONL-backed append log per block in
/// `dir`. The runtime sees only the store; the file is this provider's
/// implementation detail.
///
/// Keys are assembly-scoped paths (`demo/shell`, `demo/sub/inner`,
/// `child#2/kv`), laid out as directories under `dir`. Segments are
/// sanitized so a hostile block name can't escape it. Sanitizing is not
/// injective (`a b` and `a_b`), and a filesystem may ignore case (`Web`
/// and `web`), so a file is claimed by the first block key mapped to it
/// and refused (`Conflict`) to any other: two blocks never share a log.
fn transcript_provider(dir: PathBuf, fresh: bool) -> Arc<TranscriptProvider> {
    let claimed = std::sync::Mutex::new(HashMap::<String, String>::new());
    Arc::new(move |block: &str| {
        let file = transcript_file(&dir, block);
        {
            let mut claimed = claimed.lock().unwrap_or_else(|e| e.into_inner());
            let owner = claimed
                .entry(file.to_string_lossy().to_lowercase())
                .or_insert_with(|| block.to_string());
            if owner != block {
                return Err(structfs_core_store::Error::conflict(format!(
                    "blocks '{owner}' and '{block}' would share the transcript {}; rename one",
                    file.display()
                )));
            }
        }
        if fresh {
            // A new recording replaces the old transcript; appending to a
            // previous run's entries would corrupt both.
            let _ = std::fs::remove_file(&file);
        } else if !file.exists() {
            return Err(structfs_core_store::Error::store(
                "transcript",
                "replay",
                format!("no transcript for block '{block}' at {}", file.display()),
            ));
        }
        Ok(host_store(LogStore::open(JsonlFileBacking::new(&file))?))
    })
}

/// A recording's transcripts for a management store's restores to replay
/// (`--transcripts`), by key, read only: each as far as it has been
/// written when a restore opens it (a line still being written is left
/// out), so a recording the run is still writing is read safely.
fn recording_reader(dir: PathBuf) -> Arc<TranscriptProvider> {
    Arc::new(move |name: &str| {
        let file = transcript_file(&dir, name);
        if !file.exists() {
            return Err(structfs_core_store::Error::store(
                "transcript",
                "replay",
                format!("no transcript '{name}' at {}", file.display()),
            ));
        }
        Ok(host_store(LogStore::open(JsonlFileBacking::reading(
            &file,
        ))?))
    })
}

/// The file holding `block`'s transcript in `dir`: the key's segments as
/// directories, each sanitized, the last named `<segment>.transcript.jsonl`.
fn transcript_file(dir: &std::path::Path, block: &str) -> PathBuf {
    let mut file = dir.to_path_buf();
    for segment in block.split('/') {
        let safe: String = segment
            .chars()
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' | '#' | '.' => c,
                _ => '_',
            })
            .collect();
        file.push(if safe == ".." { "__".to_string() } else { safe });
    }
    file.set_file_name(format!(
        "{}.transcript.jsonl",
        file.file_name().unwrap_or_default().to_string_lossy()
    ));
    file
}

/// `dir`'s session log, which `--at` needs.
fn read_session(dir: &std::path::Path) -> Vec<SessionEntry> {
    let session = dir.join("session.jsonl");
    if !session.exists() {
        usage_error(format!("--at needs {}", session.display()));
    }
    LogStore::open(JsonlFileBacking::new(&session))
        .and_then(|mut log| featherweight_runtime::transcript::read_log_sync(&mut log))
        .and_then(|items| {
            items
                .into_iter()
                .map(structfs_serde_store::from_value::<SessionEntry>)
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_else(|e| usage_error(format!("{} is not a session log: {e}", session.display())))
}

/// Per-block seek horizons for "the state just after session `seq`",
/// read from `dir`'s session log.
fn seek_horizons(
    dir: &std::path::Path,
    seq: u64,
) -> Arc<featherweight_runtime::transcript::SeekPoint> {
    let entries = read_session(dir);
    let cursors = SessionEntry::cursors_at(&entries, seq)
        .unwrap_or_else(|e| usage_error(format!("cannot seek to --at {seq}: {e}")));
    Arc::new(move |key: &str| Some(cursors.get(key).copied().unwrap_or(0)))
}

/// Every other block's horizon for a seek of `block` to `stamp` (spec 16,
/// *Seek to a unit*): the session-log `seq` of `block`'s last operation
/// before its landing point, as `--at SEQ` would place them. `at` is the
/// `--at` value as given, echoed in usage errors.
fn unit_horizons(
    dir: &std::path::Path,
    at: &str,
    block: &str,
    unit: Option<&str>,
    stamp: u64,
) -> Arc<featherweight_runtime::transcript::SeekPoint> {
    let file = transcript_file(dir, block);
    let lines = LogStore::open(JsonlFileBacking::new(&file))
        .and_then(|mut log| featherweight_runtime::transcript::read_log_sync(&mut log))
        .unwrap_or_else(|e| usage_error(format!("cannot read {}: {e}", file.display())));
    let ops = featherweight_runtime::transcript::unit_horizon_in(&lines, unit, stamp)
        .unwrap_or_else(|e| usage_error(format!("cannot seek to --at {at}: {e}")));
    if ops == 0 {
        return Arc::new(|_: &str| Some(0));
    }
    let session = read_session(dir);
    let landing = session
        .iter()
        .filter(|entry| entry.block == block && !entry.observation)
        .nth(usize::try_from(ops - 1).unwrap_or(usize::MAX))
        .map(|entry| entry.seq)
        .unwrap_or_else(|| {
            usage_error(format!(
                "cannot seek to --at {at}: the session log holds fewer than {ops} of its \
                 operations"
            ))
        });
    let cursors = SessionEntry::cursors_at(&session, landing)
        .unwrap_or_else(|e| usage_error(format!("cannot seek to --at {at}: {e}")));
    Arc::new(move |key: &str| Some(cursors.get(key).copied().unwrap_or(0)))
}

/// What `--at` names: a session-log `seq`, or `BLOCK@N` (the primary
/// unit) or `BLOCK@UNIT=N` (another unit).
#[derive(Debug, PartialEq, Eq)]
enum At {
    Seq(u64),
    Unit(String, Option<String>, u64),
}

/// `--at`'s value (spec 16, *Seek to a unit*): `BLOCK` is what precedes
/// the last `@`, and `UNIT` what precedes the first `=` after it (unit
/// names hold neither), so a block key may contain `@` and `/`. A
/// malformed one is a usage error.
fn parse_at(at: &str) -> Result<At, String> {
    if let Ok(seq) = at.parse() {
        return Ok(At::Seq(seq));
    }
    let Some((block, rest)) = at.rsplit_once('@').filter(|(block, _)| !block.is_empty()) else {
        return Err(format!("--at {at}: expected SEQ, BLOCK@N or BLOCK@UNIT=N"));
    };
    let (unit, n) = match rest.split_once('=') {
        Some(("", _)) => {
            return Err(format!("--at {at}: UNIT in BLOCK@UNIT=N is empty"));
        }
        Some((unit, n)) => (Some(unit.to_string()), n),
        None => (None, rest),
    };
    match n.parse() {
        Ok(n) => Ok(At::Unit(block.to_string(), unit, n)),
        Err(_) => Err(format!(
            "--at {at}: N in BLOCK@N or BLOCK@UNIT=N must be a non-negative integer"
        )),
    }
}

fn transcript_mode(modes: &Modes) -> TranscriptMode {
    if let Some(dir) = &modes.record {
        return TranscriptMode::Record(transcript_provider(dir.clone(), true));
    }
    if let Some(dir) = &modes.replay {
        return TranscriptMode::Replay(transcript_provider(dir.clone(), false));
    }
    if let Some(dir) = &modes.seek {
        // Without --at, every block replays its whole transcript before
        // going live.
        let at = modes
            .at
            .as_deref()
            .map(|at| parse_at(at).unwrap_or_else(|e| usage_error(e)));
        let to = match at {
            None => Arc::new(|_: &str| None) as Arc<featherweight_runtime::transcript::SeekPoint>,
            Some(At::Seq(_)) if modes.pause => {
                usage_error("--pause needs --at BLOCK@N: only a seek to a unit pauses")
            }
            Some(At::Seq(seq)) => seek_horizons(dir, seq),
            Some(At::Unit(target, unit, stamp)) => {
                return TranscriptMode::SeekStamp {
                    provider: transcript_provider(dir.clone(), false),
                    to: unit_horizons(
                        dir,
                        modes.at.as_deref().unwrap_or_default(),
                        &target,
                        unit.as_deref(),
                        stamp,
                    ),
                    target,
                    unit,
                    stamp,
                    pause: modes.pause,
                }
            }
        };
        return TranscriptMode::Seek {
            provider: transcript_provider(dir.clone(), false),
            to,
        };
    }
    TranscriptMode::Off
}

/// The import name a definition declares to be wired to the management
/// store `fw` runs it through.
const MANAGE_IMPORT: &str = "manage";

/// Mint the management store's checkpoint ids past every id `dir` holds.
fn continue_ids(mgmt: &featherweight_runtime::ManagementStore, dir: &std::path::Path) {
    featherweight::checkpoints::continue_ids(mgmt, dir).unwrap_or_else(|e| {
        failure(format!(
            "cannot read the checkpoints in {}: {e}",
            dir.display()
        ))
    });
}

/// Whether two directories are one (both resolved; an absent one is
/// compared as written).
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The checkpoint directory's lock, shared by the exports that run while
/// the run does (`--control`) and the one when it ends: one at a time.
type SharedDirLock = Arc<tokio::sync::Mutex<featherweight::checkpoints::DirLock>>;

/// What `fw` claimed at start-up for a managed run, before anything ran:
/// the checkpoint directory's lock and the control socket.
struct Claimed {
    dir_lock: Option<SharedDirLock>,
    control: Option<Control>,
}

/// A bound `--control` socket (none can be, off Unix).
#[cfg(unix)]
type Control = featherweight::control::ControlSocket;
#[cfg(not(unix))]
type Control = std::convert::Infallible;

/// What `--control` serves: the run's management store, writing each
/// checkpoint a client takes to `--checkpoints DIR` as soon as it is taken
/// (the run's end exports every checkpoint again, finding those there).
#[cfg(unix)]
#[derive(Clone)]
struct Served {
    mgmt: featherweight_runtime::ManagementStore,
    export: Option<(PathBuf, SharedDirLock)>,
}

#[cfg(unix)]
impl structfs_core_store::DetachedReader for Served {
    fn read_detached(
        &mut self,
        from: &structfs_core_store::Path,
    ) -> structfs_core_store::DetachedFuture<Option<structfs_core_store::Record>> {
        self.mgmt.read_detached(from)
    }
}

#[cfg(unix)]
impl structfs_core_store::DetachedWriter for Served {
    fn write_detached(
        &mut self,
        to: &structfs_core_store::Path,
        data: structfs_core_store::Record,
    ) -> structfs_core_store::DetachedFuture<structfs_core_store::Path> {
        let written = self.mgmt.write_detached(to, data);
        let mut mgmt = self.mgmt.clone();
        let export = self.export.clone();
        Box::pin(async move {
            let answered = written.await?;
            // A checkpoint taken (or imported) answers `checkpoints/<c>`.
            let parts: Vec<&str> = answered.iter().collect();
            let id = match parts.as_slice() {
                ["checkpoints", id] => id.parse::<u64>().ok(),
                _ => None,
            };
            if let (Some(id), Some((dir, lock))) = (id, export) {
                let held = lock.lock().await;
                let exported =
                    featherweight::checkpoints::export_checkpoint(&mut mgmt, &dir, &held, id).await;
                match exported {
                    Ok(exported) => {
                        for (id, error) in &exported.failed {
                            log(format_args!("fw: checkpoint {id} failed: {error}"));
                        }
                    }
                    // The client hears it: the checkpoint stands in the
                    // store, but not in DIR (the run's end tries again).
                    Err(e) => {
                        let line = format!(
                            "checkpoint {id} was taken (at {answered}) but not written to {}: \
                             {e}; the run's end tries again",
                            dir.display()
                        );
                        log(format_args!("fw: {line}"));
                        return Err(structfs_core_store::Error::store("fw", "export", line));
                    }
                }
            }
            Ok(answered)
        })
    }
}

/// Serve `mgmt` on the `--control` socket, if there is one, on a task of
/// its own until the process ends.
#[cfg_attr(not(unix), allow(unused_variables))]
fn serve_control(
    control: Option<Control>,
    mgmt: &featherweight_runtime::ManagementStore,
    checkpoints: Option<&PathBuf>,
    dir_lock: Option<&SharedDirLock>,
) {
    let Some(control) = control else {
        return;
    };
    #[cfg(unix)]
    {
        let served = Served {
            mgmt: mgmt.clone(),
            export: checkpoints.cloned().zip(dir_lock.cloned()),
        };
        tokio::spawn(featherweight::control::serve(control, served));
    }
    #[cfg(not(unix))]
    match control {}
}

/// Create the `--control` socket at `path` (a usage error, exit 2, when
/// it exists or cannot be made), to be removed when `fw` exits.
#[cfg(unix)]
fn bind_control(path: &std::path::Path) -> Control {
    let control =
        featherweight::control::ControlSocket::bind(path).unwrap_or_else(|e| usage_error(e));
    let _ = CONTROL_SOCKET.set(control.file());
    control
}

#[cfg(not(unix))]
fn bind_control(_: &std::path::Path) -> Control {
    usage_error(
        "--control serves a Unix-domain socket, which this platform lacks: drive the runtime's \
         management store from an embedding instead",
    )
}

/// The run flags `fw ctl` refuses: every argument given on the command
/// line but the subcommand's own, wherever it was placed (they are global,
/// so `matches`, the `ctl` subcommand's and its operation's may each hold
/// one).
fn refuse_run_flags(matches: &clap::ArgMatches, ctl: &clap::ArgMatches) {
    let op = ctl.subcommand().map(|(_, op)| op);
    // The run flags: every top-level argument (each is global).
    let command = <Cli as clap::CommandFactory>::command();
    let flags: Vec<&clap::Arg> = command
        .get_arguments()
        .filter(|arg| arg.get_long().is_some() && arg.is_global_set())
        .collect();
    for found in [Some(matches), Some(ctl), op].into_iter().flatten() {
        let given = flags.iter().find(|arg| {
            found.value_source(arg.get_id().as_str())
                == Some(clap::parser::ValueSource::CommandLine)
        });
        if let Some(arg) = given {
            usage_error(format!(
                "fw ctl runs nothing, so it takes no run flags: drop --{}",
                arg.get_long().unwrap_or_default()
            ));
        }
    }
}

/// How long `fw ctl` waits for a read's reply without `--timeout`: an
/// immediate read answers at once, and one that parks is asked for with
/// `--timeout 0`.
const CTL_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// `fw ctl SOCKET read|write`: one operation on the management store a
/// running `fw` serves at SOCKET, waiting at most `timeout` seconds (0:
/// no limit; by default [`CTL_READ_TIMEOUT`] for a read, no limit for a
/// write) for the reply; exits 0 with its answer printed, 1 when refused,
/// unreachable or unanswered, 2 on a usage error.
fn ctl(socket: &std::path::Path, op: &CtlOp, timeout: Option<u64>) -> ! {
    use featherweight::control::{self, Request};
    use structfs_core_store::Path;
    let path = |raw: &str| {
        Path::parse(raw).unwrap_or_else(|e| usage_error(format!("ctl: bad path '{raw}': {e}")))
    };
    let request = match op {
        CtlOp::Read { path: raw } => Request::Read(path(raw)),
        CtlOp::Write { path: raw, value } => {
            let json: serde_json::Value = serde_json::from_str(value)
                .unwrap_or_else(|e| usage_error(format!("ctl: the value is not JSON: {e}")));
            let value = if control::is_envelope(&json) {
                control::value_from_wire(&json)
            } else {
                structfs_serde_store::json_to_value(json)
            }
            .unwrap_or_else(|e| usage_error(format!("ctl: the value: {e}")));
            Request::Write(path(raw), value)
        }
    };
    let timeout = match (timeout, op) {
        (Some(0), _) | (None, CtlOp::Write { .. }) => None,
        (Some(secs), _) => Some(Duration::from_secs(secs)),
        (None, CtlOp::Read { .. }) => Some(CTL_READ_TIMEOUT),
    };
    ctl_call(socket, &request, op, timeout)
}

#[cfg(not(unix))]
fn ctl_call(
    _: &std::path::Path,
    _: &featherweight::control::Request,
    _: &CtlOp,
    _: Option<Duration>,
) -> ! {
    usage_error("ctl: control sockets are Unix-domain sockets, which this platform lacks")
}

/// Send `request` and print its answer ([`ctl`]).
#[cfg(unix)]
fn ctl_call(
    socket: &std::path::Path,
    request: &featherweight::control::Request,
    op: &CtlOp,
    timeout: Option<Duration>,
) -> ! {
    use featherweight::control;
    use structfs_core_store::Value;
    match control::call(socket, request, timeout) {
        Err(e) => failure(format!("ctl: {e}")),
        // `fw: conflict: …`: the refusal's kind, then its message.
        Ok(Err(refusal)) => failure(refusal),
        Ok(Ok(None)) => {
            log(format_args!(
                "fw: {} is absent",
                match op {
                    CtlOp::Read { path } | CtlOp::Write { path, .. } => path,
                }
            ));
            exit(0)
        }
        Ok(Ok(Some(value))) => {
            let line = match (op, &value) {
                // A write answers the path it wrote: printed as it is.
                (CtlOp::Write { .. }, Value::String(answered)) => answered.clone(),
                _ => match structfs_serde_store::value_to_json(value.clone()) {
                    Ok(json) => json.to_string(),
                    // Bytes, or a non-finite float: the lossless document.
                    Err(_) => control::value_to_wire(&value)
                        .map(|json| json.to_string())
                        .unwrap_or_else(|e| failure(format!("ctl: the answer: {e}"))),
                },
            };
            println!("{line}");
            exit(0)
        }
    }
}

/// Run `def` (or, for `fw restore`, the checkpoint) through a management
/// store as any run is ([`run_until_stopped`]: a stopping signal stops it
/// gracefully within `--stop-timeout`, then forcibly), export the
/// checkpoints taken to `--checkpoints` when given, release the instance,
/// and exit as [`finish`] does: with the public block's code, or dying of
/// the signal after a forced stop.
async fn managed(
    runtime: &Runtime,
    cli: &Cli,
    def: &AssemblyDef,
    mut imports: HashMap<String, featherweight_runtime::HostStore>,
    base_dir: &std::path::Path,
    mut stop: tokio::sync::watch::Receiver<Option<Stopping>>,
    Claimed { dir_lock, control }: Claimed,
) -> (Arc<featherweight_runtime::AssemblyInstance>, Ended) {
    use structfs_core_store::{DetachedWriter, Path, Record, Value};
    let mgmt = runtime.management_store(base_dir);
    if def.imports.contains_key(MANAGE_IMPORT) {
        imports.insert(MANAGE_IMPORT.to_string(), mgmt.host_store());
    }
    let mut mgmt = mgmt
        .with_imports(imports)
        .with_verification(cli.verify_pages)
        .with_archive_quota(cli.checkpoint_quota());
    // A restore's `replay` names transcripts of this recording, by key.
    if let Some(dir) = cli.transcripts() {
        mgmt = mgmt.with_transcripts(recording_reader(dir.clone()));
    }
    // A restore imports the checkpoint it names (and its items) only: at
    // its own id when it comes from the directory the run writes to (so
    // the export finds it there, the same), else at the next id.
    let restored = match &cli.command {
        Command::Restore {
            dir, checkpoint, ..
        } => {
            let same = cli
                .checkpoints
                .as_ref()
                .is_some_and(|out| same_dir(out, dir));
            if !same {
                if let Some(out) = &cli.checkpoints {
                    continue_ids(&mgmt, out);
                }
            }
            Some(
                featherweight::checkpoints::import(
                    &mut mgmt,
                    dir,
                    *checkpoint,
                    same || cli.checkpoints.is_none(),
                )
                .await
                .unwrap_or_else(|e| failure(format!("cannot restore: {e}"))),
            )
        }
        _ => None,
    };
    // This run's ids continue past every id DIR holds: its export never
    // writes over theirs (reading none of them).
    if let Some(dir) = &cli.checkpoints {
        continue_ids(&mgmt, dir);
    }
    let observing = match &cli.command {
        Command::Restore { observe, .. } => observe.clone(),
        _ => Vec::new(),
    };
    let request = match &cli.command {
        Command::Restore { accept, .. } => {
            let id = restored.expect("a restore imported its checkpoint");
            let mut request = std::collections::BTreeMap::from([(
                "from".to_string(),
                structfs_core_store::Reference::new(format!("checkpoints/{id}")).to_value(),
            )]);
            request.insert(
                "accept".to_string(),
                Value::Array(accept.iter().map(|m| Value::from(m.as_str())).collect()),
            );
            // Inspected, a fork acts on nothing: held until released.
            if !observing.is_empty() {
                request.insert("start".to_string(), Value::from("held"));
            }
            Value::Map(request)
        }
        _ => def.to_value(),
    };
    let handle = mgmt
        .write_detached(
            &Path::parse("instances").expect("valid"),
            Record::parsed(request),
        )
        .await
        .unwrap_or_else(|e| failure(e));
    let assembly = mgmt
        .instance(&handle)
        .unwrap_or_else(|| failure(format!("the management store answered {handle}")));
    if !observing.is_empty() {
        let inspected = inspect(&mut mgmt, &handle, def, &observing, &mut stop).await;
        // The fork was held throughout: shut down held, it runs nothing
        // (spec 16). A stop that came during the reads ends it at once.
        let grace = match inspected {
            Ok(_) => UNSIGNALLED_SHUTDOWN,
            Err(_) => Duration::ZERO,
        };
        assembly.shutdown(grace).await;
        let _ = mgmt
            .write_detached(&handle, Record::parsed(Value::Null))
            .await;
        RUN_FINISHED.store(true, std::sync::atomic::Ordering::SeqCst);
        match inspected {
            Ok(failed) => exit(i32::from(failed)),
            Err(stopping) => exit_of_signal(stopping.signal),
        }
    }
    // A restored checkpoint of a stopped Block (at a breakpoint, or its
    // own `stopped` return) holds its instance from the start (spec 16,
    // *Restoring*), as a --pause does: only a management client can let it
    // run, so without one it is refused rather than left holding.
    if control.is_none() && matches!(cli.command, Command::Restore { .. }) {
        if let Some(stopped) = held_block(&mut mgmt, &handle).await {
            assembly.shutdown(Duration::ZERO).await;
            let _ = mgmt
                .write_detached(&handle, Record::parsed(Value::Null))
                .await;
            let which = match stopped.as_slice() {
                [] => "a block".to_string(),
                [one] => format!("block {one}"),
                many => format!("blocks {}", many.join(", ")),
            };
            usage_error(format!(
                "the checkpoint holds {which} stopped, so its restore would hold until a \
                 management client releases it (`turn {{\"resume\": true}}`): give --control \
                 SOCKET to serve one"
            ));
        }
    }
    // From here another process may drive the instance (`--control`).
    serve_control(control, &mgmt, cli.checkpoints.as_ref(), dir_lock.as_ref());
    // Test hook (`tests/control.rs`): a main-thread panic once serving.
    if std::env::var_os("FW_TEST_PANIC_WHEN_SERVING").is_some() {
        panic!("FW_TEST_PANIC_WHEN_SERVING");
    }
    let ended = run_until_stopped(&assembly, &mut stop).await;
    if let Some(dir) = &cli.checkpoints {
        let held = dir_lock.expect("the checkpoint directory's lock is taken at start-up");
        let held = held.lock().await;
        match featherweight::checkpoints::export(&mut mgmt, dir, &held).await {
            Ok(exported) => {
                // Failed captures are said once, and released.
                for (id, error) in &exported.failed {
                    log(format_args!("fw: checkpoint {id} failed: {error}"));
                }
                if !exported.written.is_empty() {
                    log(format_args!(
                        "fw: {} checkpoint(s) written to {}",
                        exported.written.len(),
                        dir.display()
                    ));
                }
            }
            Err(e) => failure(format!("cannot write the checkpoints: {e}")),
        }
    }
    let _ = mgmt
        .write_detached(&handle, Record::parsed(Value::Null))
        .await;
    (assembly, ended)
}

/// When the instance `handle` names is held (`turn.held` is the
/// instance's, the same for every Block): the transcript keys of the
/// Blocks that hold it stopped (`turn.status` `stopped`, or a breakpoint
/// `hit`), which may be none that say so. `None` when it is not held.
async fn held_block(
    mgmt: &mut featherweight_runtime::ManagementStore,
    handle: &structfs_core_store::Path,
) -> Option<Vec<String>> {
    use structfs_core_store::{path, DetachedReader, Path, PathComponent, Value};
    let value = |found: Result<Option<structfs_core_store::Record>, _>| {
        found
            .ok()
            .flatten()
            .and_then(|record| record.as_value().cloned())
    };
    let Some(Value::Map(blocks)) = value(mgmt.read_detached(&handle.join(&path!("blocks"))).await)
    else {
        return None;
    };
    let mut held = false;
    let mut stopped = Vec::new();
    for name in blocks.keys() {
        let turn = handle.join(&Path::from_components(vec![
            "blocks".to_string(),
            name.clone(),
            "turn".to_string(),
        ]));
        let Some(turn) = value(mgmt.read_detached(&turn).await) else {
            continue;
        };
        held |= turn.get(&path!("held")) == Some(&Value::Bool(true));
        if turn.get(&path!("status")) == Some(&Value::from("stopped"))
            || turn.get(&path!("hit")).is_some()
        {
            let key = PathComponent::key_of(name).map_or_else(|| name.clone(), |k| k.to_string());
            stopped.push(key);
        }
    }
    held.then_some(stopped)
}

/// `--observe [BLOCK=]PATH` split: the block (the public one when none is
/// named) and a path, never empty (a usage error, exit 2, before anything
/// is restored).
fn observe_target<'a>(read: &'a str, public: &'a str) -> (&'a str, &'a str) {
    let (block, path) = match read.split_once('=') {
        Some((block, path)) => (block, path),
        None => (public, read),
    };
    if path.is_empty() {
        usage_error(format!(
            "--observe {read}: PATH is empty (it names what the block is asked to read)"
        ));
    }
    (block, path)
}

/// `fw restore --observe`: read each `[BLOCK=]PATH` on the held fork
/// `handle` names, at `<handle>/blocks/<b>/observe/PATH` (spec 16), and
/// print one JSON line per read: `{"path", "value"}`, `{"path", "present":
/// false}` when absent, or `{"path", "error"}`. Whether any read failed —
/// or the stop a signal began meanwhile, which ends the reads at once.
async fn inspect(
    mgmt: &mut featherweight_runtime::ManagementStore,
    handle: &structfs_core_store::Path,
    def: &AssemblyDef,
    reads: &[String],
    stop: &mut tokio::sync::watch::Receiver<Option<Stopping>>,
) -> Result<bool, Stopping> {
    use structfs_core_store::{DetachedReader, Path, PathComponent, Value};
    // A stop a signal began, as soon as it begins.
    let mut stopped = {
        let mut stop = stop.clone();
        Box::pin(async move {
            let stopping = match stop.wait_for(Option::is_some).await {
                Ok(stopping) => *stopping,
                Err(_) => None,
            };
            match stopping {
                Some(stopping) => stopping,
                None => std::future::pending().await,
            }
        })
    };
    // The fork's Blocks by transcript key, without any `#n` instance count.
    let listing = mgmt
        .read_detached(&handle.join(&Path::parse("blocks").expect("valid")))
        .await;
    let names: Result<Vec<String>, String> = match listing {
        Ok(Some(record)) => match record.as_value() {
            Some(Value::Map(map)) => Ok(map.keys().cloned().collect()),
            other => Err(format!("the fork's blocks read as {other:?}")),
        },
        Ok(None) => Err("the fork lists no blocks".to_string()),
        Err(e) => Err(format!("cannot list the fork's blocks: {e}")),
    };
    let names = names.unwrap_or_else(|e| failure(e));
    let named = |block: &str| {
        let key = format!("{}/{block}", def.name);
        names.iter().find(|name| {
            PathComponent::key_of(name).is_some_and(|found| {
                let found = found.as_ref();
                found == key
                    || found
                        .strip_prefix(&key)
                        .and_then(|rest| rest.strip_prefix('#'))
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
        })
    };
    let mut failed = false;
    for read in reads {
        let (block, path) = observe_target(read, &def.public);
        let line = match (named(block), Path::parse(path)) {
            (None, _) => Err(format!(
                "the checkpoint holds no block '{block}' (BLOCK is a path from the top \
                 assembly, '{}')",
                def.name
            )),
            (_, Err(e)) => Err(format!("bad path '{path}': {e}")),
            (Some(name), Ok(at)) => {
                let observed = handle
                    .join(&Path::from_components(vec![
                        "blocks".to_string(),
                        name.clone(),
                        "observe".to_string(),
                    ]))
                    .join(&at);
                let answer = tokio::select! {
                    answer = mgmt.read_detached(&observed) => answer,
                    stopping = &mut stopped => return Err(stopping),
                };
                match answer {
                    Ok(found) => found
                        .map(|record| {
                            record
                                .into_value(&structfs_serde_store::MultiCodec::standard())
                                .and_then(structfs_serde_store::value_to_json)
                                .map_err(|e| e.to_string())
                        })
                        .transpose(),
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        let line = match line {
            Ok(Some(value)) => serde_json::json!({"path": read, "value": value}),
            Ok(None) => serde_json::json!({"path": read, "present": false}),
            Err(error) => {
                failed = true;
                serde_json::json!({"path": read, "error": error})
            }
        };
        println!("{line}");
    }
    Ok(failed)
}

/// How a run ended: its shutdown's report, the stop that was forced (if
/// one was), and how long the shutdown was given.
struct Ended {
    report: featherweight_runtime::ShutdownReport,
    forced: Option<Stopping>,
    waited: Duration,
}

/// Run `assembly` until its public block ends, or until a stopping signal
/// stops it: gracefully until the stop's deadline (`--stop-timeout`),
/// forcibly after; then shut it down.
async fn run_until_stopped(
    assembly: &featherweight_runtime::AssemblyInstance,
    stop: &mut tokio::sync::watch::Receiver<Option<Stopping>>,
) -> Ended {
    let unforced = |report, waited| Ended {
        report,
        forced: None,
        waited,
    };
    let stopping = tokio::select! {
        () = assembly.wait_public_terminal() => None,
        stopping = stop.wait_for(Option::is_some) => stopping.ok().and_then(|s| *s),
    };
    let Some(stopping) = stopping else {
        let report = assembly.shutdown(UNSIGNALLED_SHUTDOWN).await;
        return unforced(report, UNSIGNALLED_SHUTDOWN);
    };
    // Graceful until the deadline: every block is asked to stop, and
    // the public block has until then to end.
    assembly.request_shutdown();
    let Some(deadline) = stopping.deadline.map(tokio::time::Instant::from_std) else {
        // No deadline: the public block ends when it ends.
        assembly.wait_public_terminal().await;
        let report = assembly.shutdown(UNSIGNALLED_SHUTDOWN).await;
        return unforced(report, UNSIGNALLED_SHUTDOWN);
    };
    let ended = tokio::time::timeout_at(deadline, assembly.wait_public_terminal())
        .await
        .is_ok();
    if !ended {
        // Past the deadline: the stop is forced at once.
        let report = assembly.shutdown(Duration::ZERO).await;
        return Ended {
            report,
            forced: Some(stopping),
            waited: Duration::ZERO,
        };
    }
    // What is left shares the deadline, but has at least a little
    // time: a public block that ended just in time keeps its code.
    let left = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .max(MIN_REST_SHUTDOWN);
    let report = assembly.shutdown(left).await;
    unforced(report, left)
}

/// Exit as the run ended: dying of the signal after a forced stop, else
/// with the public block's code (spec 05) — never 0 after a shutdown that
/// left work behind.
fn finish(cli: &Cli, assembly: &featherweight_runtime::AssemblyInstance, ended: Ended) -> ! {
    let Ended {
        report,
        forced,
        waited,
    } = ended;
    if let Some(stopping) = forced {
        flush_output();
        log(format_args!(
            "fw: assembly '{}' did not stop within {} s: stopped forcibly",
            assembly.name, cli.stop_timeout
        ));
        stall_forced_stop_for_tests();
        exit_of_signal(stopping.signal);
    }
    // The run's own outcome decides the exit from here: no watchdog.
    RUN_FINISHED.store(true, std::sync::atomic::Ordering::SeqCst);
    let public = assembly.public_cell();
    if public.state() == featherweight_runtime::BlockState::Failed {
        failure(format!(
            "assembly '{}' failed: {}",
            assembly.name,
            public.last_error().unwrap_or_default()
        ));
    }
    if !report.complete() {
        // The run's outcome stands, but work outlived the shutdown deadline:
        // say so, and never report such a run as a clean success.
        let providers = report
            .providers
            .iter()
            .filter(|provider| !provider.is_quiescent())
            .count();
        flush_output();
        log(format_args!(
            "fw: assembly '{}' did not shut down cleanly: {} block(s) unjoined, \
             {} provider(s) still busy after {:.1}s",
            assembly.name,
            report.remaining.len(),
            providers,
            waited.as_secs_f64()
        ));
    }
    // The public block's exit code is the process's (spec 05: what it
    // declared at iso/shutdown/complete, or its run's return). A code
    // outside the portable 0..=255 range exits 1, and a non-quiescent
    // shutdown never exits 0.
    let code = match public.exit_code() {
        0 if !report.complete() => 1,
        code => u8::try_from(code).map(i32::from).unwrap_or(1),
    };
    exit(code);
}

fn main() {
    // A panic that ends the process reports into a cooked terminal; one a
    // block's run catches is left to that run, which restores its own.
    // Blocks run only on the multi-thread runtime's workers and blocking
    // pool, so only a main-thread panic ends the process.
    featherweight_runtime::console::restore_host_terminal_on_fatal_panic(
        featherweight_runtime::console::panic_ends_process,
    );
    // Such a panic unwinds out of `main` without passing [`exit`], so it
    // removes the `--control` socket here (then reports as before).
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if featherweight_runtime::console::panic_ends_process(std::thread::current().name()) {
            remove_control_socket();
        }
        report(info);
    }));
    // So does a signal that ends it.
    exit_on_signals();
    // Every connection a block serves is a host socket: a shell's default
    // soft limit (256 on macOS) would cap a server at a few dozen clients.
    featherweight::raise_open_file_limit();
    let matches = <Cli as clap::CommandFactory>::command().get_matches();
    let cli =
        <Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    // A client: it runs nothing.
    if let Command::Ctl {
        socket,
        op,
        timeout,
    } = &cli.command
    {
        if let Some(("ctl", ctl_matches)) = matches.subcommand() {
            refuse_run_flags(&matches, ctl_matches);
        }
        ctl(socket, op, *timeout);
    }
    let modes = &cli.modes;
    if let Command::Check(check) = &cli.command {
        check_only(&cli);
        exit(check::run(
            check,
            modes.seed.unwrap_or(0),
            cli.grants.memory_limit,
        ));
    }
    if !cli.managed() && (cli.verify_pages || cli.checkpoint_quota.is_some()) {
        usage_error(
            "--verify-pages and --checkpoint-quota apply to a run through a management store: \
             give --checkpoints DIR or --control SOCKET, or use `fw restore`",
        );
    }
    // A pausing seek holds its instance until a management client releases
    // it (spec 16, *Holds*): without one, it would hold until killed.
    if modes.pause && cli.control.is_none() {
        usage_error(
            "--pause holds the instance at its landing until a management client releases it \
             (`paused false`) or steps it; give --control SOCKET to serve one (`fw ctl SOCKET \
             write instances/outstanding/0/paused false`), or nothing could release it",
        );
    }
    if let (Some(_), Command::Restore { observe, .. }) = (&cli.control, &cli.command) {
        if !observe.is_empty() {
            usage_error(
                "--control with --observe: the inspected fork is released as soon as its reads \
                 end, so there is nothing to drive",
            );
        }
    }
    // One writer per checkpoint directory, from before anything runs: a
    // second `fw` writing there refuses now, not after its run.
    let dir_lock = cli.checkpoints.as_ref().map(|dir| {
        Arc::new(tokio::sync::Mutex::new(
            featherweight::checkpoints::DirLock::take(dir).unwrap_or_else(|e| usage_error(e)),
        ))
    });
    // The control socket, likewise: one that exists is refused now.
    let control = cli.control.as_deref().map(bind_control);

    let transcripts = transcript_mode(modes);
    let determinism = match (modes.seed, modes.sim) {
        (Some(seed), _) => Determinism::Seeded { seed },
        (_, Some(seed)) => Determinism::Simulation { seed },
        _ => Determinism::Live,
    };
    // --session FILE: explicit wins; --record DIR implies DIR/session.jsonl.
    let session_file = modes
        .session
        .clone()
        .or_else(|| modes.record.as_ref().map(|dir| dir.join("session.jsonl")));

    let (def, base_dir) = match &cli.command {
        Command::Shell => (
            AssemblyDef::from_str(DEMO_ASSEMBLY).unwrap_or_else(|e| failure(e)),
            PathBuf::from("."),
        ),
        Command::Run { assembly } => {
            let source = std::fs::read_to_string(assembly)
                .unwrap_or_else(|e| failure(format!("cannot read {}: {e}", assembly.display())));
            let base = assembly
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let mut def = AssemblyDef::from_str(&source).unwrap_or_else(|e| failure(e));
            // The block being run prints to the terminal unless it says
            // not to.
            featherweight::default_public_stdio(&mut def, &source);
            (def, base)
        }
        // The definition the checkpoint holds, with its artifacts by blob.
        Command::Restore {
            dir, checkpoint, ..
        } => (
            featherweight::checkpoints::definition(dir, *checkpoint)
                .unwrap_or_else(|e| failure(format!("cannot restore: {e}"))),
            dir.clone(),
        ),
        Command::Check(_) => unreachable!("fw check returned above"),
        Command::Ctl { .. } => unreachable!("`fw ctl` exits before anything runs"),
    };
    // `--observe` is checked before anything is restored.
    if let Command::Restore { observe, .. } = &cli.command {
        for read in observe {
            observe_target(read, &def.public);
        }
    }
    // A recording for restores to replay, only where one can be issued.
    if cli.transcripts.is_some() && !(cli.managed() && cli.restores(&def)) {
        usage_error(
            "--transcripts names what a management store's restores replay, and nothing here \
             can issue one: give --control SOCKET (or run `fw shell`, or an assembly that \
             imports $manage)",
        );
    }
    let grant = NetworkGrant::new(cli.grants.publish.clone(), cli.grants.allow_connect.clone());
    grant
        .check(&def, &base_dir)
        .unwrap_or_else(|e| usage_error(e));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| failure(format!("cannot start the async runtime: {e}")));
    let mut config = RuntimeConfig::new(rt.handle().clone())
        .with_transcripts(transcripts)
        .with_effect_payloads(modes.record_effects)
        .with_determinism(determinism);
    // `$net`: the live network, or — when the transcript is the world —
    // nothing at all (no switch, no host sockets, no published ports).
    let mut imports = HashMap::new();
    if def.imports.contains_key(network::IMPORT) {
        let net = match modes.replay {
            Some(_) => network::unmounted(),
            None => grant
                .import(rt.handle().clone(), &def, &base_dir)
                .unwrap_or_else(|e| usage_error(e)),
        };
        imports.insert(network::IMPORT.to_string(), net);
    }
    if let Some(file) = session_file {
        // A fresh log per run: a session is one run's timeline.
        let _ = std::fs::remove_file(&file);
        match LogStore::open(JsonlFileBacking::new(&file)) {
            Ok(log) => config = config.with_session_log(host_store(log)),
            Err(e) => failure(format!("cannot open session log {}: {e}", file.display())),
        }
    }
    // Observation turns are witnessed apart (spec 16): DIR/observation.jsonl.
    if let Some(dir) = &modes.record {
        let file = dir.join("observation.jsonl");
        let _ = std::fs::remove_file(&file);
        match LogStore::open(JsonlFileBacking::new(&file)) {
            Ok(log) => config = config.with_observation_log(host_store(log)),
            Err(e) => failure(format!(
                "cannot open observation log {}: {e}",
                file.display()
            )),
        }
    }
    register_builtins(&mut config);
    // The WIT component binding is an adapter, not a core concern: the
    // CLI opts in so component artifacts run alongside core modules.
    match cli.grants.memory_limit {
        None => featherweight_component::register(&mut config),
        Some(bytes) => {
            // Both bindings' engines, with the raised ceiling (engines start
            // their epoch tickers on the runtime).
            let _entered = rt.enter();
            let core = CoreWasmEngine::with_limits(1, 10_000, bytes).unwrap_or_else(|e| failure(e));
            config = config.with_core_engine(core);
            let component = featherweight_component::ComponentEngine::with_limits(
                featherweight_runtime::adapter::DEFAULT_EPOCH_INTERVAL,
                bytes,
            )
            .unwrap_or_else(|e| failure(e));
            config.register_loader(Arc::new(
                featherweight_component::ComponentLoader::with_engine(component),
            ));
        }
    }
    let runtime = Runtime::new(config);

    // From here a stopping signal stops the assembly gracefully, even one
    // that arrives while it is being instantiated.
    let mut stop = arm_graceful_stop(Duration::from_secs(cli.stop_timeout));
    // Through a management store: checkpoints taken, exported, restored.
    if cli.managed() {
        let (assembly, ended) = rt.block_on(managed(
            &runtime,
            &cli,
            &def,
            imports,
            &base_dir,
            stop,
            Claimed { dir_lock, control },
        ));
        finish(&cli, &assembly, ended);
    }
    let (assembly, ended) = rt.block_on(async {
        let assembly = runtime
            .instantiate_async(&def, imports, &base_dir)
            .await
            .unwrap_or_else(|e| failure(e));
        let ended = run_until_stopped(&assembly, &mut stop).await;
        (assembly, ended)
    });
    finish(&cli, &assembly, ended);
}

#[cfg(test)]
mod tests {
    use super::{flag_bytes, memory_hint, parse_at, transcript_provider, At};

    /// zaqaru's case: `memory.max` 4 GiB under `--memory-limit 2G` is
    /// refused by the runtime in its own terms, and fw names the flag value
    /// that admits it.
    #[test]
    fn a_refused_declared_need_names_the_flag() {
        let err = featherweight_runtime::adapter::MemoryBudget::explicit(2 << 30)
            .admit(Some(4 << 30))
            .unwrap_err()
            .to_string();
        let hint = memory_hint(&err).expect("a hint");
        assert!(hint.contains("--memory-limit 4G or more"), "{hint}");
        assert!(hint.contains("omit --memory-limit"), "{hint}");
        assert_eq!(memory_hint("some other failure"), None);
        assert_eq!(flag_bytes(3 << 20), "3M");
        assert_eq!(flag_bytes((3 << 20) + 1), "4M");
        assert_eq!(flag_bytes(1536), "1536");
        assert_eq!(flag_bytes(2048), "2K");
    }

    /// Spec 16 test 48: `--at BLOCK@UNIT=N` splits at the last `@` and the
    /// first `=` after it, for block keys that contain `@` and `/`;
    /// `BLOCK@N` stays the primary unit; a malformed `N` is a usage error.
    #[test]
    fn at_parses_a_unit() {
        let unit = |block: &str, unit: Option<&str>, n| {
            Ok(At::Unit(block.to_string(), unit.map(str::to_string), n))
        };
        assert_eq!(parse_at("12"), Ok(At::Seq(12)));
        assert_eq!(parse_at("demo/board@1500"), unit("demo/board", None, 1500));
        assert_eq!(
            parse_at("demo/board@board_ms=1500"),
            unit("demo/board", Some("board_ms"), 1500)
        );
        assert_eq!(
            parse_at("demo/b@x/y@time=2000000000"),
            unit("demo/b@x/y", Some("time"), 2_000_000_000)
        );
        // The last `@` ends the block; an `=` before it is the block's.
        assert_eq!(parse_at("a=b@c@u=7"), unit("a=b@c", Some("u"), 7));
        // The first `=` after it ends the unit.
        assert!(parse_at("a@u=7=8").is_err());
        for bad in ["@5", "a@", "a@x", "a@u=", "a@=5", "a@u=-1", "a@-1", "bad"] {
            assert!(parse_at(bad).is_err(), "{bad}");
        }
    }

    /// Archive R2-N5: the management store's quota is --checkpoint-quota,
    /// else 4 times --memory-limit, else 1 GiB.
    #[test]
    fn the_checkpoint_quota_defaults_to_four_memories() {
        use clap::Parser;
        let quota = |args: &[&str]| {
            let mut all = vec!["fw", "run", "a.json", "--checkpoints", "d"];
            all.extend_from_slice(args);
            super::Cli::try_parse_from(all).unwrap().checkpoint_quota()
        };
        assert_eq!(quota(&[]), 1 << 30);
        assert_eq!(quota(&["--memory-limit", "64M"]), 4 * (64 << 20));
        assert_eq!(
            quota(&["--memory-limit", "64M", "--checkpoint-quota", "1M"]),
            1 << 20
        );
    }

    /// Keys that differ only by case (which a filesystem may ignore) or by
    /// a sanitized character never share one transcript file; the key
    /// that claimed it may open it again.
    #[test]
    fn blocks_never_share_a_transcript_file() {
        let dir = tempfile::tempdir().unwrap();
        let provider = transcript_provider(dir.path().to_path_buf(), true);
        for (first, second) in [("demo/Web", "demo/web"), ("demo/a b", "demo/a_b")] {
            assert!(provider(first).is_ok(), "{first}");
            let refused = provider(second).err().expect(second).to_string();
            assert!(refused.contains("would share the transcript"), "{refused}");
            assert!(provider(first).is_ok(), "{first} again");
        }
        assert!(provider("demo/other").is_ok());
    }
}
