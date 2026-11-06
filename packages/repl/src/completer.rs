use reedline::{Completer, Span, Suggestion};

use crate::command_table::{self, CommandSpec, COMMANDS};

/// Command completer for the REPL, driven by the command table.
///
/// Offers each command's name and its multi-letter aliases (single-letter
/// aliases such as `r` complete to nothing useful).
pub struct ReplCompleter {
    commands: Vec<(&'static str, &'static CommandSpec)>,
}

impl ReplCompleter {
    pub fn new() -> Self {
        Self {
            commands: COMMANDS
                .iter()
                .flat_map(|spec| {
                    spec.spellings()
                        .filter(|s| s.len() > 1)
                        .map(move |s| (s, spec))
                })
                .collect(),
        }
    }
}

impl Default for ReplCompleter {
    fn default() -> Self {
        Self::new()
    }
}

impl Completer for ReplCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let mut suggestions = Vec::new();

        // After a capture prefix (`@reg `) the command word follows, and
        // only a capturable command may.
        let (capture, rest) = command_table::split_capture_prefix(&line[..pos]);
        let offset = pos - rest.len();
        let line_to_pos = rest;
        let words: Vec<&str> = line_to_pos.split_whitespace().collect();

        if words.is_empty() || (words.len() == 1 && !line_to_pos.ends_with(char::is_whitespace)) {
            // Completing the command itself
            let prefix = words.first().copied().unwrap_or("");
            let start = offset + line_to_pos.rfind(prefix).unwrap_or(0);

            for (spelling, spec) in &self.commands {
                if spelling.starts_with(prefix) && (capture.is_none() || spec.capturable) {
                    suggestions.push(Suggestion {
                        value: spelling.to_string(),
                        description: Some(spec.summary.to_string()),
                        style: None,
                        extra: None,
                        span: Span::new(start, pos),
                        append_whitespace: true,
                        match_indices: None,
                    });
                }
            }
        }

        suggestions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(suggestions: &[Suggestion]) -> Vec<&str> {
        suggestions.iter().map(|s| s.value.as_str()).collect()
    }

    #[test]
    fn offers_every_command_and_multi_letter_alias() {
        let mut completer = ReplCompleter::new();
        let all = completer.complete("", 0);
        let all = values(&all);
        for spec in COMMANDS {
            assert!(all.contains(&spec.name), "{} missing", spec.name);
        }
        for alias in ["get", "set", "quit", "regs"] {
            assert!(all.contains(&alias), "{alias} missing");
        }
        assert!(!all.contains(&"r") && !all.contains(&"q"));
        assert!(all.contains(&"ls") && all.contains(&"mounts"));

        // Each multi-letter spelling is offered exactly once.
        let mut offered = all.clone();
        offered.sort_unstable();
        if let Some(pair) = offered.windows(2).find(|pair| pair[0] == pair[1]) {
            panic!("`{}` is offered more than once: {all:?}", pair[0]);
        }
        let expected: Vec<&str> = COMMANDS
            .iter()
            .flat_map(|spec| spec.spellings())
            .filter(|s| s.len() > 1)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(
            offered, expected,
            "offered suggestions (left) must be exactly the multi-letter spellings (right)"
        );
    }

    #[test]
    fn default_creates_same_as_new() {
        let default: ReplCompleter = Default::default();
        assert_eq!(default.commands.len(), ReplCompleter::new().commands.len());
    }

    #[test]
    fn complete_partial_command_returns_matches() {
        let mut completer = ReplCompleter::new();
        let suggestions = completer.complete("rea", 3);
        assert_eq!(values(&suggestions), vec!["read"]);
        assert_eq!(suggestions[0].span.start, 0);
        assert_eq!(suggestions[0].span.end, 3);
        assert!(suggestions[0].append_whitespace);
        assert_eq!(
            suggestions[0].description.as_deref(),
            Some(COMMANDS[0].summary)
        );
    }

    #[test]
    fn complete_prefixes() {
        let mut completer = ReplCompleter::new();
        for (prefix, expected) in [
            ("e", "exit"),
            ("q", "quit"),
            ("w", "write"),
            ("s", "set"),
            ("p", "pwd"),
            ("m", "mounts"),
            ("l", "ls"),
        ] {
            let suggestions = completer.complete(prefix, prefix.len());
            assert!(
                values(&suggestions).contains(&expected),
                "{prefix} -> {expected}"
            );
        }
    }

    #[test]
    fn the_command_after_a_capture_prefix_completes() {
        let mut completer = ReplCompleter::new();
        let line = "@out re";
        let suggestions = completer.complete(line, line.len());
        assert_eq!(values(&suggestions), vec!["read"]);
        assert_eq!(suggestions[0].span.start, 5);
        assert_eq!(suggestions[0].span.end, 7);
        // Only capturable commands are offered.
        let all = completer.complete("@out ", 5);
        let all = values(&all);
        assert!(all.contains(&"read") && all.contains(&"ls"), "{all:?}");
        for not_capturable in ["cd", "help", "exit", "registers"] {
            assert!(!all.contains(&not_capturable), "{not_capturable}");
        }
        // The prefix itself, and arguments after the command, do not.
        assert!(completer.complete("@out", 4).is_empty());
        assert!(completer.complete("@out read ", 10).is_empty());
    }

    #[test]
    fn only_the_first_word_completes() {
        let mut completer = ReplCompleter::new();
        assert!(completer.complete("read ", 5).is_empty());
        assert!(completer.complete("read /path", 10).is_empty());
        assert!(completer.complete("xyz", 3).is_empty());
        assert_eq!(values(&completer.complete("help", 4)), vec!["help"]);
    }
}
