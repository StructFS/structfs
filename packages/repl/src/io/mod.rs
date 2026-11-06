//! I/O abstraction for the REPL.
//!
//! This module defines the interface between the REPL core and its host environment.
//! The core interacts only through the `IoHost` trait, allowing different hosts
//! (terminal, Wasm, testing) to provide their own implementations.

pub mod types;

#[cfg(test)]
pub mod test_host;

pub use types::*;

#[cfg(test)]
pub use test_host::TestHost;

/// Error type for I/O operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Host interface for REPL I/O operations.
///
/// The REPL core calls these methods to interact with the user.
/// Different hosts can implement this trait to provide terminal I/O,
/// browser-based I/O, or mock I/O for testing.
///
/// Every type a host builds has a public constructor ([`InputLine::new`],
/// [`Output::normal`] and friends, [`PromptConfig::new`]), so hosts can live
/// outside this crate:
///
/// ```
/// use std::collections::VecDeque;
/// use structfs_repl::io::{InputLine, IoError, IoHost, Output, PromptConfig, Signal};
/// use structfs_repl::{ExitReason, ReplCore};
///
/// /// Feeds scripted lines and records what the core prints.
/// struct Scripted {
///     lines: VecDeque<String>,
///     ready: Option<InputLine>,
///     printed: Vec<String>,
///     prompt: PromptConfig,
/// }
///
/// impl IoHost for Scripted {
///     fn wait_for_input(&mut self) -> Result<(), IoError> {
///         self.ready = self.lines.pop_front().map(InputLine::new);
///         Ok(())
///     }
///     fn read_input(&mut self) -> Result<Option<InputLine>, IoError> {
///         Ok(self.ready.take())
///     }
///     fn read_signal(&mut self) -> Result<Option<Signal>, IoError> {
///         // Out of script: end of input.
///         Ok(self.ready.is_none().then_some(Signal::Eof))
///     }
///     fn write_output(&mut self, output: Output) -> Result<(), IoError> {
///         self.printed.push(output.text);
///         Ok(())
///     }
///     fn write_prompt(&mut self, config: PromptConfig) -> Result<(), IoError> {
///         self.prompt = config;
///         Ok(())
///     }
/// }
///
/// let mut host = Scripted {
///     lines: ["write @greeting \"hi\"", "read @greeting", "cd /ctx"]
///         .map(String::from)
///         .into(),
///     ready: None,
///     printed: Vec::new(),
///     prompt: PromptConfig::new(0, "/"),
/// };
/// let mut core = ReplCore::new();
/// let exit = core.run(&mut host).unwrap();
/// assert_eq!(exit, ExitReason::Eof);
/// assert!(host.printed.iter().any(|text| text.contains("Goodbye")));
/// assert_eq!(host.prompt.current_path, "/ctx");
/// assert_eq!(
///     core.context_mut().get_register("greeting").unwrap(),
///     Some("hi".into())
/// );
/// ```
pub trait IoHost {
    /// Wait for input to become available.
    ///
    /// This may block (for terminal hosts) or return immediately (for async hosts).
    /// After this returns, `read_input()` should return `Some(InputLine)` if
    /// input is ready, or `read_signal()` should return `Some(Signal)` if a
    /// signal was received.
    fn wait_for_input(&mut self) -> Result<(), IoError>;

    /// Read the next input line, if available.
    ///
    /// Returns `None` if no input is ready. Call `wait_for_input()` first
    /// to ensure input is available.
    fn read_input(&mut self) -> Result<Option<InputLine>, IoError>;

    /// Read any pending signal (Ctrl+C, Ctrl+D).
    ///
    /// Returns `None` if no signal is pending.
    fn read_signal(&mut self) -> Result<Option<Signal>, IoError>;

    /// Write output to the user.
    fn write_output(&mut self, output: Output) -> Result<(), IoError>;

    /// Update the prompt configuration.
    ///
    /// The host uses this to render the prompt before the next input.
    fn write_prompt(&mut self, config: PromptConfig) -> Result<(), IoError>;

    /// Flush any buffered output.
    fn flush(&mut self) -> Result<(), IoError> {
        Ok(())
    }
}
