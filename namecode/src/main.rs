//! Command-line interface for namecode encoding/decoding.
//!
//! `namecode encode | namecode decode` is the identity: `decode` answers a
//! string `encode` passes through (a valid identifier not starting with
//! `_N_`) with that string itself. `decode --strict` accepts only `_N_`
//! encodings, which is what the library's `decode` does.

use std::io::{self, BufRead, Write};

fn print_usage() {
    eprintln!("namecode - Encode Unicode strings as valid programming identifiers");
    eprintln!();
    eprintln!("Usage:");
    eprintln!("  namecode encode <string>...           Encode strings");
    eprintln!("  namecode decode [--strict] <string>...  Decode strings");
    eprintln!("  namecode encode                       Read strings from stdin, one per line");
    eprintln!("  namecode decode [--strict]            Read encoded strings from stdin");
    eprintln!();
    eprintln!("decode inverts encode for every string: an identifier that encode passes");
    eprintln!("through decodes to itself. --strict (in any position) accepts only _N_");
    eprintln!("encodings. Other options are refused (exit 2); `--` ends options.");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  namecode encode 'hello world'");
    eprintln!("  namecode decode '_N_helloworld__fa0b'");
    eprintln!("  echo 'foo-bar' | namecode encode | namecode decode");
}

/// Split a command's arguments into the `--strict` flag (accepted in any
/// position, and only when `command` is `decode`) and the inputs. Any other
/// `--option` is a usage error; `--` ends options, so every later argument
/// is an input even if it starts with `--`.
fn split_args(command: &str, args: &[String]) -> Result<(bool, Vec<String>), String> {
    let (mut strict, mut inputs, mut options_done) = (false, Vec::new(), false);
    for arg in args {
        match arg.as_str() {
            "--" if !options_done => options_done = true,
            "--strict" if !options_done && command == "decode" => strict = true,
            flag if !options_done && flag.starts_with("--") => {
                return Err(format!("Unknown option for {command}: {flag}"));
            }
            input => inputs.push(input.to_string()),
        }
    }
    Ok((strict, inputs))
}

/// Decode one string. Unless `strict`, a string that `encode` passes
/// through stands for itself, so decoding inverts encoding for every input.
/// Anything else that is not a canonical encoding is still an error.
fn decode_one(input: &str, strict: bool) -> Result<String, namecode::DecodeError> {
    match namecode::decode(input) {
        Err(namecode::DecodeError::NotEncoded) if !strict && namecode::encode(input) == input => {
            Ok(input.to_string())
        }
        result => result,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        print_usage();
        std::process::exit(1);
    };

    let parsed = || match split_args(command, &args[1..]) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            print_usage();
            std::process::exit(2);
        }
    };
    match command.as_str() {
        "encode" => {
            let (_, inputs) = parsed();
            if !inputs.is_empty() {
                for arg in &inputs {
                    println!("{}", namecode::encode(arg));
                }
            } else {
                each_stdin_line(|line| Ok(namecode::encode(line)));
            }
        }
        "decode" => {
            let (strict, inputs) = parsed();
            if !inputs.is_empty() {
                for arg in &inputs {
                    match decode_one(arg, strict) {
                        Ok(decoded) => println!("{}", decoded),
                        Err(e) => {
                            eprintln!("Error decoding '{}': {}", arg, e);
                            std::process::exit(1);
                        }
                    }
                }
            } else {
                each_stdin_line(|line| decode_one(line, strict));
            }
        }
        "help" | "--help" | "-h" => {
            print_usage();
        }
        _ => {
            eprintln!("Unknown command: {}", command);
            print_usage();
            std::process::exit(1);
        }
    }
}

/// Apply `transform` to every stdin line, writing results to stdout; exit 1
/// on the first read or transform error.
fn each_stdin_line(transform: impl Fn(&str) -> Result<String, namecode::DecodeError>) {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                eprintln!("Error reading input: {}", e);
                std::process::exit(1);
            }
        };
        match transform(&line) {
            Ok(out) => {
                let _ = writeln!(stdout, "{}", out);
            }
            Err(e) => {
                eprintln!("Error decoding '{}': {}", line, e);
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_inverts_encode_for_every_input() {
        for s in [
            "",
            "foo",
            "_",
            "foo__bar",
            "hello world",
            "_N_test",
            "_N_helloworld__fa0b",
            "名前",
            "🦀",
        ] {
            assert_eq!(decode_one(&namecode::encode(s), false).unwrap(), s);
        }
    }

    #[test]
    fn strict_mode_accepts_only_encodings() {
        assert_eq!(
            decode_one("foo", true),
            Err(namecode::DecodeError::NotEncoded)
        );
        assert_eq!(
            decode_one("_N_helloworld__fa0b", true).unwrap(),
            "hello world"
        );
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn strict_is_accepted_in_any_position_and_other_options_are_refused() {
        for list in [
            &["--strict", "a", "b"][..],
            &["a", "--strict", "b"],
            &["a", "b", "--strict"],
        ] {
            assert_eq!(
                split_args("decode", &args(list)),
                Ok((true, args(&["a", "b"])))
            );
        }
        assert_eq!(
            split_args("decode", &args(&["a"])),
            Ok((false, args(&["a"])))
        );
        assert!(split_args("decode", &args(&["a", "--strcit"])).is_err());
        assert!(split_args("encode", &args(&["--strict", "a"])).is_err());
        // `--` ends options, so a literal `--strict` can still be an input.
        assert_eq!(
            split_args("encode", &args(&["--", "--strict"])),
            Ok((false, args(&["--strict"])))
        );
        assert_eq!(
            split_args("decode", &args(&["--strict", "--", "--x"])),
            Ok((true, args(&["--x"])))
        );
    }

    #[test]
    fn non_identifiers_and_bad_encodings_are_still_errors() {
        // Neither is anything `encode` produces.
        assert!(decode_one("hello world", false).is_err());
        assert!(decode_one("_N___", false).is_err());
        assert!(decode_one("_N_abc__6", false).is_err());
    }
}
