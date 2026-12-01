//! `fw`: the Featherweight Isotope runtime CLI.
//!
//! - `fw shell` runs the built-in demo assembly: an interactive shell
//!   block wired to kv, echo, and logger service blocks.
//! - `fw run <assembly.(json|yaml)>` instantiates an assembly definition
//!   and waits for its public block to finish.
//!
//! Recording, replay, seek, determinism, and the session log are
//! orthogonal flags accepted before or after the subcommand.
//!
//! An assembly that imports `$net` gets the network
//! (`featherweight::network`); `-p/--publish` and `--allow-connect` say
//! what it may reach on the host, and `--memory-limit` sets the ceiling a
//! wasm block's declared linear memory is admitted against.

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

/// The demo: a shell as the public block, with services wired in.
const DEMO_ASSEMBLY: &str = r#"
assembly: fw-demo
version: "0.1.0"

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

    /// The most linear memory a wasm block's manifest may declare
    /// (`memory.max`; default 4G): BYTES, or with a K, M or G suffix
    /// (powers of 1024). A block declaring more is refused; a block
    /// declaring nothing gets 64 MiB (or this, when lower).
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

    /// With --seek: stop the replay at SEQ on DIR/session.jsonl's timeline.
    #[arg(long, value_name = "SEQ", global = true, requires = "seek")]
    at: Option<u64>,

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
/// catches whatever did not end before the process does. A run a signal
/// ended dies of that signal ([`die_of`]), however it got here.
fn exit(code: i32) -> ! {
    flush_output();
    featherweight_runtime::restore_host_terminal();
    if let Some(signal) = signalled() {
        die_of(signal);
    }
    std::process::exit(code);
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

/// On any of [`ENDING_SIGNALS`], end the process as [`exit`] does (output
/// flushed, the terminal cooked), then die of the signal ([`die_of`]). The
/// flush is brief (1 s, as for a fatal panic): a SIGHUP may come from a
/// terminal that is gone, whose writes fail at once, or from one nobody
/// reads. Restoring the terminal never waits on it (crossterm applies the
/// saved mode at once, and a vanished terminal refuses it), so the process
/// always ends.
///
/// A signal `fw` was started ignoring (`nohup`, or a non-interactive
/// shell's `&` for SIGINT and SIGQUIT) stays ignored: only signals whose
/// action is not `SIG_IGN` are caught.
///
/// A thread of its own waits for the signals, so a runtime whose workers
/// are all busy (or a run still being set up) is ended all the same; the
/// handlers only wake it, and record the signal ([`signalled`]) for a run
/// that the signal ends another way first — a vanished terminal's SIGHUP
/// also ends the console's input, so the public block may end and `fw`
/// exit before this thread does. Without the handlers a signal would end
/// the process with the terminal left raw. The runtime keeps no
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
    let received = SIGNALLED.get_or_init(Arc::default);
    for &signal in &caught {
        // The iterator handles the signal either way: this only records it.
        let _ = signal_hook::flag::register_usize(signal, received.clone(), signal as usize);
    }
    let _ = std::thread::Builder::new()
        .name("fw-signals".into())
        .spawn(move || {
            if let Some(signal) = signals.forever().next() {
                featherweight_runtime::console::flush_host_output(Duration::from_secs(1));
                featherweight_runtime::restore_host_terminal();
                die_of(signal);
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

/// The last of [`ENDING_SIGNALS`] received (0 for none), set by the
/// signal handler itself.
#[cfg(unix)]
static SIGNALLED: std::sync::OnceLock<Arc<std::sync::atomic::AtomicUsize>> =
    std::sync::OnceLock::new();

/// The ending signal `fw` received, if any.
#[cfg(unix)]
fn signalled() -> Option<i32> {
    let signal = SIGNALLED.get()?.load(std::sync::atomic::Ordering::SeqCst);
    i32::try_from(signal).ok().filter(|signal| *signal != 0)
}

#[cfg(not(unix))]
fn exit_on_signals() {}

#[cfg(not(unix))]
fn signalled() -> Option<i32> {
    None
}

/// Exit with a usage error (code 2).
fn usage_error(message: impl std::fmt::Display) -> ! {
    flush_output();
    featherweight_runtime::restore_host_terminal();
    eprintln!("fw: {message}");
    exit(2);
}

/// Exit with a run failure (code 1).
fn failure(message: impl std::fmt::Display) -> ! {
    flush_output();
    featherweight_runtime::restore_host_terminal();
    eprintln!("fw: {message}");
    exit(1);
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
        let mut file = dir.clone();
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

/// Per-block seek horizons for "the state just after session `seq`",
/// read from `dir`'s session log.
fn seek_horizons(
    dir: &std::path::Path,
    seq: u64,
) -> Arc<featherweight_runtime::transcript::SeekPoint> {
    let session = dir.join("session.jsonl");
    if !session.exists() {
        usage_error(format!("--at needs {}", session.display()));
    }
    let entries = LogStore::open(JsonlFileBacking::new(&session))
        .and_then(|mut log| featherweight_runtime::transcript::read_log_sync(&mut log))
        .and_then(|items| {
            items
                .into_iter()
                .map(structfs_serde_store::from_value::<SessionEntry>)
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_else(|e| {
            usage_error(format!("{} is not a session log: {e}", session.display()))
        });
    let cursors = SessionEntry::cursors_at(&entries, seq)
        .unwrap_or_else(|e| usage_error(format!("cannot seek to --at {seq}: {e}")));
    Arc::new(move |key: &str| Some(cursors.get(key).copied().unwrap_or(0)))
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
        let to = match modes.at {
            None => Arc::new(|_: &str| None) as Arc<featherweight_runtime::transcript::SeekPoint>,
            Some(seq) => seek_horizons(dir, seq),
        };
        return TranscriptMode::Seek {
            provider: transcript_provider(dir.clone(), false),
            to,
        };
    }
    TranscriptMode::Off
}

fn main() {
    // A panic that ends the process reports into a cooked terminal; one a
    // block's run catches is left to that run, which restores its own.
    // Blocks run only on the multi-thread runtime's workers and blocking
    // pool, so only a main-thread panic ends the process.
    featherweight_runtime::console::restore_host_terminal_on_fatal_panic(
        featherweight_runtime::console::panic_ends_process,
    );
    // So does a signal that ends it.
    exit_on_signals();
    // Every connection a block serves is a host socket: a shell's default
    // soft limit (256 on macOS) would cap a server at a few dozen clients.
    featherweight::raise_open_file_limit();
    let cli = Cli::parse();
    let modes = &cli.modes;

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

    let (source, base_dir) = match &cli.command {
        Command::Shell => (DEMO_ASSEMBLY.to_string(), PathBuf::from(".")),
        Command::Run { assembly } => {
            let source = std::fs::read_to_string(assembly)
                .unwrap_or_else(|e| failure(format!("cannot read {}: {e}", assembly.display())));
            let base = assembly
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            (source, base)
        }
    };
    let def = AssemblyDef::from_str(&source).unwrap_or_else(|e| failure(e));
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

    let (assembly, report) = rt.block_on(async {
        let assembly = runtime
            .instantiate_async(&def, imports, &base_dir)
            .await
            .unwrap_or_else(|e| failure(e));
        assembly.wait_public_terminal().await;
        let report = assembly.shutdown(Duration::from_secs(5)).await;
        (assembly, report)
    });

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
        eprintln!(
            "fw: assembly '{}' did not shut down cleanly: {} block(s) unjoined, \
             {} provider(s) still busy after 5s",
            assembly.name,
            report.remaining.len(),
            providers
        );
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

#[cfg(test)]
mod tests {
    use super::transcript_provider;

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
