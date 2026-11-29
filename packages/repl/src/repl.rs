//! Platform-independent REPL core.
//!
//! This module contains the main REPL loop logic.

use structfs_core_store::mount_store::StoreFactory;

use crate::commands::{self, format_path, CommandResult};
use crate::io::{ExitReason, IoError, IoHost, Output, PromptConfig, Signal};
use crate::mounts::CoreReplStoreFactory;
use crate::store_context::StoreContext;

/// The platform-independent REPL core.
///
/// It runs commands against a [`StoreContext`]: the default one
/// ([`ReplCore::new`]), or one an embedder built ([`ReplCore::with_context`]).
/// For a REPL that must stay inside one directory and off the network, use
/// [`StoreContext::confined`] with a
/// [`ConfinedReplStoreFactory`](crate::ConfinedReplStoreFactory): confining
/// only `sys` is not enough, since `ctx/mounts` can mount `local`, `log`,
/// `recording` (host paths), `http` and edge `network` stores.
pub struct ReplCore<F: StoreFactory = CoreReplStoreFactory> {
    ctx: StoreContext<F>,
}

impl ReplCore {
    /// Create a new REPL core with default stores.
    pub fn new() -> Self {
        Self::with_context(StoreContext::new())
    }
}

impl<F: StoreFactory> ReplCore<F> {
    /// A REPL core over an existing context: its mounts, registers,
    /// current path and factory.
    pub fn with_context(ctx: StoreContext<F>) -> Self {
        Self { ctx }
    }

    /// Run the REPL loop, reading/writing through the provided I/O host.
    pub fn run(&mut self, io: &mut impl IoHost) -> Result<ExitReason, IoError> {
        self.write_banner(io)?;
        for warning in self.ctx.take_warnings() {
            io.write_output(Output::error(warning))?;
        }

        loop {
            self.update_prompt(io)?;
            io.wait_for_input()?;

            if let Some(signal) = io.read_signal()? {
                match signal {
                    Signal::Eof => {
                        io.write_output(Output::info("Goodbye!"))?;
                        io.flush()?;
                        return Ok(ExitReason::Eof);
                    }
                    Signal::Interrupt => {
                        io.write_output(Output::info("^C (use 'exit' to quit)"))?;
                        continue;
                    }
                }
            }

            let input = match io.read_input()? {
                Some(input) => input,
                None => continue,
            };

            let result = commands::execute(&input.line, &mut self.ctx);

            match result {
                CommandResult::Ok { display: None, .. } => {}
                CommandResult::Ok {
                    display: Some(output),
                    ..
                } => {
                    io.write_output(Output::normal(output))?;
                }
                CommandResult::Error(msg) => {
                    io.write_output(Output::error(msg))?;
                }
                CommandResult::Exit => {
                    io.write_output(Output::info("Goodbye!"))?;
                    io.flush()?;
                    return Ok(ExitReason::UserExit);
                }
            }

            io.flush()?;
        }
    }

    /// Get a reference to the store context.
    pub fn context(&self) -> &StoreContext<F> {
        &self.ctx
    }

    /// Get a mutable reference to the store context.
    pub fn context_mut(&mut self) -> &mut StoreContext<F> {
        &mut self.ctx
    }

    fn write_banner(&self, io: &mut impl IoHost) -> Result<(), IoError> {
        io.write_output(Output::banner(BANNER))
    }

    fn update_prompt(&self, io: &mut impl IoHost) -> Result<(), IoError> {
        let current_path = format_path(self.ctx.current_path());

        io.write_prompt(PromptConfig::new(self.ctx.mount_count(), current_path))
    }
}

impl Default for ReplCore {
    fn default() -> Self {
        Self::new()
    }
}

const BANNER: &str = r#"
  _____ _                   _   _____ ____
 / ____| |                 | | |  ___/ ___|
| (___ | |_ _ __ _   _  ___| |_| |_  \___ \
 \___ \| __| '__| | | |/ __| __|  _|  ___) |
 ____) | |_| |  | |_| | (__| |_| |   |____/
|_____/ \__|_|   \__,_|\___|\___|_|

Type 'help' for available commands, 'exit' to quit.
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::TestHost;
    use crate::mounts::DEFAULT_MOUNTS;

    #[test]
    fn test_exit_command() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_input("exit");

        let result = core.run(&mut host);

        assert!(matches!(result, Ok(ExitReason::UserExit)));
        assert!(host.output_text().contains("Goodbye"));
        assert!(host.errors().is_empty(), "{:?}", host.errors());
    }

    #[test]
    fn test_eof_signal() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_signal(Signal::Eof);

        assert!(matches!(core.run(&mut host), Ok(ExitReason::Eof)));
    }

    #[test]
    fn test_interrupt_then_exit() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_signal(Signal::Interrupt);
        host.queue_input("exit");

        assert!(matches!(core.run(&mut host), Ok(ExitReason::UserExit)));
        assert!(host.output_text().contains("^C"));
    }

    #[test]
    fn test_read_sys_time() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_inputs(["read /ctx/sys/time/now", "exit"]);

        let result = core.run(&mut host);

        assert!(matches!(result, Ok(ExitReason::UserExit)));
        // Should have output containing a timestamp
        assert!(host.output_text().contains('T'));
    }

    #[test]
    fn errors_are_reported_as_errors() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_inputs(["bogus", "exit"]);
        core.run(&mut host).unwrap();
        assert_eq!(host.errors().len(), 1);
    }

    #[test]
    fn an_injected_context_confines_sys() {
        let root = tempfile::tempdir().unwrap();
        let factory = crate::ConfinedReplStoreFactory::new(root.path()).unwrap();
        let ctx = StoreContext::confined(factory);
        let mut core = ReplCore::with_context(ctx);
        let mut host = TestHost::new();
        host.queue_inputs([
            "read /ctx/sys/env",
            "read /ctx/sys/proc/self/cwd",
            "write /ctx/sys/proc/self/cwd \"/tmp\"",
            // A sys mounted later is confined too.
            "write /ctx/mounts/more {\"type\": \"sys\"}",
            "read /more/env",
            "exit",
        ]);
        assert_eq!(core.run(&mut host).unwrap(), ExitReason::UserExit);
        let outputs: Vec<String> = host
            .output_with_style(crate::io::OutputStyle::Normal)
            .into_iter()
            .map(crate::commands::strip_ansi_codes)
            .collect();
        // Empty environments, and a cwd that reveals nothing.
        assert_eq!(outputs[0].trim(), "{}", "{outputs:?}");
        assert!(outputs[1].contains("\"/\""), "{outputs:?}");
        assert_eq!(host.errors().len(), 1, "{:?}", host.errors());
        assert!(
            host.errors()[0].contains("ermission"),
            "{:?}",
            host.errors()
        );
        assert_eq!(outputs.last().unwrap().trim(), "{}", "{outputs:?}");
        // The two default brokers are left out (the network is refused),
        // `more` was added.
        assert_eq!(core.context().mount_count(), DEFAULT_MOUNTS.len() - 1);
    }

    #[test]
    fn a_confined_repl_mounts_nothing_outside_its_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let escaped = outside.path().join("escaped.json");
        let factory = crate::ConfinedReplStoreFactory::new(root.path()).unwrap();
        let mut ctx = StoreContext::confined(factory);
        assert!(ctx.take_warnings().is_empty());
        let mut run = |line: String| crate::commands::execute(&line, &mut ctx);
        let refused = |result: CommandResult| match result {
            CommandResult::Error(message) => message,
            other => panic!("expected a refusal, got {other:?}"),
        };

        // Host paths outside the root, by absolute path, `..`, or symlink.
        for (kind, path) in [
            ("local", escaped.display().to_string()),
            ("log", outside.path().join("l.jsonl").display().to_string()),
            ("recording", outside.path().display().to_string()),
            ("local", "../escaped.json".to_string()),
        ] {
            let message = refused(run(format!(
                "write /ctx/mounts/x {{\"type\": \"{kind}\", \"path\": \"{path}\"}}"
            )));
            assert!(message.contains("outside"), "{kind} {path}: {message}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
            let message = refused(run(
                "write /ctx/mounts/x {\"type\": \"local\", \"path\": \"link/f.json\"}".into(),
            ));
            assert!(message.contains("outside"), "{message}");
        }
        assert!(!escaped.exists());

        // The network.
        for config in [
            "{\"type\": \"http\", \"url\": \"https://api.test\"}",
            "{\"type\": \"httpbroker\"}",
            "{\"type\": \"backgroundhttpbroker\"}",
        ] {
            let message = refused(run(format!("write /ctx/mounts/net {config}")));
            assert!(message.contains("ermission"), "{message}");
        }

        // Inside the root, relative or absolute, works.
        run("write /ctx/mounts/notes {\"type\": \"local\", \"path\": \"notes.json\"}".into());
        run("write /notes/a 1".into());
        assert!(root.path().join("notes.json").exists());
        let inside = root.path().join("log.jsonl").display().to_string();
        assert!(matches!(
            run(format!(
                "write /ctx/mounts/log {{\"type\": \"log\", \"path\": \"{inside}\"}}"
            )),
            CommandResult::Ok { .. }
        ));
    }

    #[test]
    fn a_memory_network_is_driven_from_the_repl() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_inputs([
            "write /ctx/mounts/net {\"type\": \"network\"}",
            "@l write /net/tcp/listen {\"port\": 7}",
            "@c write /net/tcp/connect {\"to\": \"127.0.0.1:7\"}",
            "read *@l/ready",
            "@a read *@l/accept",
            "read @l",
            "read @c",
            "read @a",
            "write *@c/tx \"hello\"",
            // `@a` holds the Reference accept answered (`tcp/conns/1`,
            // relative to the network); `*@a` rebases it on `/net`.
            "read *@a/rx/64",
            "write *@c null",
            "read *@a/rx/64",
            "read *@a/state",
            "ls /net",
            "read /net",
            // The network's docs are a help topic.
            "read /ctx/help/net/title",
            "help net",
            "write /ctx/mounts/net null",
            "exit",
        ]);
        assert_eq!(core.run(&mut host).unwrap(), ExitReason::UserExit);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let text = crate::commands::strip_ansi_codes(&host.output_text());
        // Handles come back as paths under the mount.
        assert!(text.contains("/net/tcp/listeners/0"), "{text}");
        assert!(text.contains("/net/tcp/conns/0"), "{text}");
        assert!(text.contains("tcp/conns/1"), "{text}");
        // The bytes arrived, then EOF after the close.
        let hello =
            crate::commands::format_ir_value(&structfs_core_store::Value::Bytes(b"hello".to_vec()));
        assert!(text.contains(&hello), "{text}");
        assert!(text.contains("peer_closed"), "{text}");
        assert!(text.contains("structfs.network"), "{text}");
        assert!(text.contains("tcp/listen"), "{text}");
        // `ls` names the profile's sections; `read` links them.
        for section in ["interfaces", "resolve", "tcp", "udp", "docs", "meta"] {
            assert!(text.contains(&format!("  {section}")), "{section}: {text}");
        }
        assert!(text.contains("\"path\": \"tcp\""), "{text}");
    }

    #[test]
    fn overlay_links_and_copied_registers_dereference_to_their_targets() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_inputs([
            // `data/odd` first: once `data` is mounted, `ctx/mounts/data/odd`
            // addresses its config.
            "write /ctx/mounts/data/odd {\"type\": \"memory\"}",
            "write /ctx/mounts/data {\"type\": \"memory\"}",
            "write /data/odd/marker \"in-odd\"",
            // The overlay lists the mount beneath /data as a root-relative
            // link, not one relative to the store at /data.
            "@l read /data",
            "@t read @l/odd",
            "read *@t/marker",
            // Help topics are overlay links too.
            "write /ctx/mounts/net {\"type\": \"network\"}",
            "@hl read /ctx/help",
            "@ht read @hl/net",
            "read *@ht/title",
            // A copied register keeps its origin.
            "@ln write /net/tcp/listen {\"port\": 7}",
            "write /net/tcp/connect {\"to\": \"127.0.0.1:7\"}",
            "@a read *@ln/accept",
            "write @b @a",
            "read *@b/state",
            // A mount deeper beneath a listing entry makes it an overlay
            // link too (`deep` lists `x` as `{path: "deep/x"}`).
            "write /ctx/mounts/deep/x/y {\"type\": \"memory\"}",
            "write /ctx/mounts/deep {\"type\": \"memory\"}",
            "write /deep/x/y/v \"deep-v\"",
            "@dl read /deep",
            "@dx read @dl/x",
            "read *@dx/y/v",
            "exit",
        ]);
        assert_eq!(core.run(&mut host).unwrap(), ExitReason::UserExit);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
        let normal: Vec<String> = host
            .output_with_style(crate::io::OutputStyle::Normal)
            .into_iter()
            .map(crate::commands::strip_ansi_codes)
            .collect();
        for expected in [
            "\"in-odd\"",
            "\"structfs.network\"",
            "\"open\"",
            "\"deep-v\"",
        ] {
            assert!(
                normal.iter().any(|line| line.trim() == expected),
                "{expected}: {normal:?}"
            );
        }
    }

    #[test]
    fn a_hand_written_reference_dereferences_from_the_root() {
        let mut core = ReplCore::new();
        let mut host = TestHost::new();
        host.queue_inputs([
            "write /ctx/mounts/data {\"type\": \"memory\"}",
            "write /data/x 1",
            // Not captured from a read: the Reference is root-relative.
            "write @r {\"path\": \"data/x\"}",
            "read *@r",
            // A string register still names a path as written.
            "write @s \"/data/x\"",
            "read *@s",
            // Neither a string nor a Reference.
            "write @n 5",
            "read *@n",
            "exit",
        ]);
        assert_eq!(core.run(&mut host).unwrap(), ExitReason::UserExit);
        let errors = host.errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("Reference"), "{errors:?}");
        let normal = host.output_with_style(crate::io::OutputStyle::Normal);
        let ones = normal
            .iter()
            .filter(|line| crate::commands::strip_ansi_codes(line).trim() == "1")
            .count();
        assert_eq!(ones, 2, "{normal:?}");
    }

    #[test]
    fn a_confined_repl_refuses_the_edge_but_mounts_a_memory_network() {
        let root = tempfile::tempdir().unwrap();
        let factory = crate::ConfinedReplStoreFactory::new(root.path()).unwrap();
        let mut core = ReplCore::with_context(StoreContext::confined(factory));
        let mut host = TestHost::new();
        host.queue_inputs([
            "write /ctx/mounts/edge {\"type\": \"network\", \"edge\": true, \"allow\": [\"*:443\"]}",
            "write /ctx/mounts/net {\"type\": \"network\"}",
            "write /net/tcp/listen {\"port\": 80}",
            "exit",
        ]);
        assert_eq!(core.run(&mut host).unwrap(), ExitReason::UserExit);
        let errors = host.errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("ermission"), "{errors:?}");
        let text = crate::commands::strip_ansi_codes(&host.output_text());
        assert!(text.contains("/net/tcp/listeners/0"), "{text}");

        let allowed = crate::ConfinedReplStoreFactory::new(root.path())
            .unwrap()
            .with_network(true);
        assert!(allowed.permits(&crate::MountConfig::Network(crate::NetworkConfig::edge())));
    }

    #[test]
    fn a_confined_factory_can_allow_the_network() {
        let root = tempfile::tempdir().unwrap();
        let factory = crate::ConfinedReplStoreFactory::new(root.path())
            .unwrap()
            .with_network(true);
        let ctx = StoreContext::confined(factory);
        assert_eq!(ctx.mount_count(), DEFAULT_MOUNTS.len());
        assert!(crate::ConfinedReplStoreFactory::new(root.path().join("absent")).is_err());
    }

    #[test]
    fn prompt_counts_mounts_as_they_change() {
        let mut core = ReplCore::new();
        // The prompt is written before each line is read, so the last
        // prompt reflects every command before `exit`.
        let mut host = TestHost::new();
        host.queue_inputs(["write /ctx/mounts/a {\"type\": \"memory\"}", "exit"]);
        core.run(&mut host).unwrap();
        assert_eq!(
            host.last_prompt().unwrap().mount_count,
            DEFAULT_MOUNTS.len() + 1
        );

        let mut host = TestHost::new();
        host.queue_inputs(["write /ctx/mounts/a null", "cd /ctx", "exit"]);
        core.run(&mut host).unwrap();
        let prompt = host.last_prompt().unwrap();
        assert_eq!(prompt.mount_count, DEFAULT_MOUNTS.len());
        assert_eq!(prompt.current_path, "/ctx");
        assert_eq!(core.context().current_path().to_string(), "ctx");
        assert_eq!(core.context_mut().mount_count(), DEFAULT_MOUNTS.len());
    }
}
