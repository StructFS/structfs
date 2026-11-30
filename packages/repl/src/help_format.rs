//! Rendering help documents and the built-in command summary.
//!
//! A help document is whatever a store serves at its `docs` path. The
//! renderer works from the shapes those documents use rather than a fixed
//! list of keys, so every key a docs store produces is shown:
//!
//! - `title` and `description` head the page;
//! - a map of strings is a table, `{key: text}` (`paths`, `operations`,
//!   `syntax`, `subsystems`, `aliases`);
//! - an array of strings is a list (`rules`, `see_also`); in `example` and
//!   `examples` each string is a command line, and `children` are the
//!   sub-topics, shown as the `help` command that opens each;
//! - an array of maps is a list of records, each headed by its `syntax`,
//!   `name`, `type`, `path` or `title` (`commands`, `types`, `examples`),
//!   with its other fields beneath;
//! - `keywords` (search metadata) is one dimmed line.
//!
//! Sections come in a fixed reading order (see `SECTION_ORDER`), then any
//! other key alphabetically.

use std::collections::BTreeMap;

use nu_ansi_term::{Color, Style};

use structfs_core_store::Value;

use crate::command_table::COMMANDS;
use crate::commands::format_ir_value;
use crate::help_store::topic_address;
use crate::mounts::DEFAULT_MOUNTS;

fn heading(text: &str) -> String {
    Style::new().bold().paint(text).to_string()
}

fn cmd_style() -> Style {
    Style::new().bold().fg(Color::Cyan)
}

fn arg_style() -> Style {
    Style::new().fg(Color::Yellow)
}

fn dim() -> Style {
    Color::White.dimmed()
}

/// The widest key column before a description moves to its own line.
const KEY_WIDTH: usize = 28;

/// Sections in reading order; any other key follows alphabetically.
const SECTION_ORDER: &[&str] = &[
    "commands",
    "aliases",
    "syntax",
    "paths",
    "operations",
    "subsystems",
    "types",
    "rules",
    "examples",
    "example",
    "see_also",
    "children",
    "keywords",
];

/// Fields that head a record (an item of an array of maps), by priority.
const HEAD_FIELDS: &[&str] = &["syntax", "name", "type", "path", "title"];

/// The built-in help: every command, the default mounts, register syntax.
///
/// This describes a default REPL ([`DEFAULT_MOUNTS`] as listed); the
/// `help` command describes the mounts its own context made instead.
pub fn format_help() -> String {
    let defaults: Vec<(&str, String)> = DEFAULT_MOUNTS
        .iter()
        .map(|mount| (mount.name, mount.summary.to_string()))
        .collect();
    format_help_with_mounts(&defaults)
}

/// [`format_help`] with `mounts` (name, summary) as the default mounts.
pub(crate) fn format_help_with_mounts(mounts: &[(&str, String)]) -> String {
    let desc_style = Style::new().fg(Color::White);
    let mut help = format!("{}\n\n", heading("StructFS REPL"));

    for cmd in COMMANDS {
        let summary = if cmd.aliases.is_empty() {
            cmd.summary.to_string()
        } else {
            format!("{} (alias: {})", cmd.summary, cmd.aliases.join(", "))
        };
        help.push_str(&format!(
            "  {:<12} {:<20} {}\n",
            cmd_style().paint(cmd.name),
            arg_style().paint(cmd.usage),
            desc_style.paint(summary)
        ));
    }

    help.push_str(&format!("\n{}\n", heading("Default Mounts")));
    for (name, summary) in mounts {
        help.push_str(&format!(
            "  {:<24} {}\n",
            arg_style().paint(format!("/{name}")),
            summary
        ));
    }

    help.push_str(&format!("\n{}\n", heading("Registers")));
    for (syntax, desc) in [
        ("@name <command>", "Capture output in register"),
        ("read @name", "Read register contents"),
        ("*@name", "Dereference register as path"),
    ] {
        help.push_str(&format!("  {:<24} {}\n", arg_style().paint(syntax), desc));
    }

    help
}

/// Root help: the built-in commands plus the topics the help store indexes
/// (`read /ctx/help`, a map keyed by topic name).
pub fn format_help_root(topics: &Value) -> String {
    format_help_root_with(format_help(), topics)
}

/// [`format_help_root`] under `help` (already rendered for the context).
pub(crate) fn format_help_root_with(help: String, topics: &Value) -> String {
    let mut output = help;

    if let Value::Map(topic_map) = topics {
        if !topic_map.is_empty() {
            output.push_str(&format!("\n{}\n", heading("Available Help Topics")));
            for t in topic_map.keys() {
                output.push_str(&format!(
                    "  {} {}\n",
                    Color::Cyan.paint(format!("help {}", t)),
                    dim().paint(format!("(read {})", topic_address(t)))
                ));
            }
        }
    }

    output
}

/// Render a help document read at `path`, with the path shown next to its
/// title. Under `/ctx/help/{topic}`, `children` are shown as the
/// `help {topic}/{child}` commands that open them.
pub fn format_help_value_with_path(value: &Value, path: &str) -> String {
    let topic = path
        .strip_prefix("/ctx/help/")
        .filter(|topic| !topic.is_empty());
    match value {
        Value::Map(map) => {
            let title = match map.get("title") {
                Some(Value::String(title)) => format!(
                    "{} {}",
                    heading(title),
                    Color::Cyan.dimmed().paint(format!("({})", path))
                ),
                _ => Color::Cyan.dimmed().paint(path).to_string(),
            };
            format!("{title}\n\n{}", render_body(map, "", topic))
        }
        other => format_help_value(other, 0),
    }
}

/// Render a help document at an indent level (two spaces per level).
pub fn format_help_value(value: &Value, indent: usize) -> String {
    let pad = "  ".repeat(indent);
    match value {
        Value::Map(map) => {
            let mut output = String::new();
            if let Some(Value::String(title)) = map.get("title") {
                output.push_str(&format!("{pad}{}\n\n", heading(title)));
            }
            output.push_str(&render_body(map, &pad, None));
            output
        }
        Value::String(s) => format!("{pad}{s}"),
        Value::Array(items) => items
            .iter()
            .map(|item| format!("{pad}• {}\n", format_help_value(item, 0)))
            .collect(),
        other => format!("{pad}{}", format_ir_value(other)),
    }
}

/// `see_also` -> `See also`.
fn section_title(key: &str) -> String {
    let words = key.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => words,
    }
}

/// The keys of a document in reading order, without the page heading.
fn ordered_keys(map: &BTreeMap<String, Value>) -> Vec<&str> {
    let known = SECTION_ORDER
        .iter()
        .copied()
        .filter(|k| map.contains_key(*k));
    let others = map
        .keys()
        .map(String::as_str)
        .filter(|k| !SECTION_ORDER.contains(k) && !matches!(*k, "title" | "description"));
    known.chain(others).collect()
}

/// Everything in a help map except its title.
fn render_body(map: &BTreeMap<String, Value>, pad: &str, topic: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(Value::String(desc)) = map.get("description") {
        out.push_str(&format!("{pad}{desc}\n\n"));
    }
    for key in ordered_keys(map) {
        render_section(&mut out, pad, key, &map[key], topic);
    }
    out.trim_end().to_string()
}

fn string_table(map: &BTreeMap<String, Value>) -> Option<Vec<(&str, &str)>> {
    map.iter()
        .map(|(k, v)| match v {
            Value::String(s) => Some((k.as_str(), s.as_str())),
            _ => None,
        })
        .collect()
}

/// A `{key: text}` table, keys aligned; a key wider than [`KEY_WIDTH`]
/// puts its text on the next line.
fn render_table(out: &mut String, pad: &str, rows: &[(&str, &str)], key_style: Style) {
    let width = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .filter(|w| *w <= KEY_WIDTH)
        .max()
        .unwrap_or(0);
    for (key, text) in rows {
        let len = key.chars().count();
        if len <= KEY_WIDTH {
            let fill = " ".repeat(width - len);
            out.push_str(&format!("{pad}  {}{fill}  {text}\n", key_style.paint(*key)));
        } else {
            out.push_str(&format!(
                "{pad}  {}\n{pad}      {}\n",
                key_style.paint(*key),
                dim().paint(*text)
            ));
        }
    }
}

/// A command line from an example: comments dimmed, commands green.
fn command_line(line: &str) -> String {
    if line.starts_with('#') {
        dim().paint(line).to_string()
    } else {
        Color::Green.paint(line).to_string()
    }
}

fn render_section(out: &mut String, pad: &str, key: &str, value: &Value, topic: Option<&str>) {
    let title = section_title(key);
    match value {
        Value::Array(items) if key == "keywords" => {
            let words: Vec<String> = items
                .iter()
                .map(|item| match item {
                    Value::String(s) => s.clone(),
                    other => format_ir_value(other),
                })
                .collect();
            out.push_str(&format!(
                "{pad}{}\n\n",
                dim().paint(format!("{title}: {}", words.join(", ")))
            ));
        }
        Value::Array(items) => {
            out.push_str(&format!("{pad}{}\n", heading(&title)));
            let records: Vec<&BTreeMap<String, Value>> = items
                .iter()
                .filter_map(|item| match item {
                    Value::Map(map) => Some(map),
                    _ => None,
                })
                .collect();
            let head_width = records
                .iter()
                .filter_map(|record| record_head(record).map(|(_, h)| h.chars().count()))
                .filter(|w| *w <= KEY_WIDTH)
                .max()
                .unwrap_or(0);
            for item in items {
                match item {
                    Value::String(s) if matches!(key, "example" | "examples") => {
                        out.push_str(&format!("{pad}  {}\n", command_line(s)));
                    }
                    Value::String(child) if key == "children" => {
                        let open = match topic {
                            Some(topic) => format!("help {topic}/{child}"),
                            None => child.clone(),
                        };
                        out.push_str(&format!("{pad}  {}\n", Color::Cyan.paint(open)));
                    }
                    Value::String(s) => out.push_str(&format!("{pad}  • {s}\n")),
                    Value::Map(record) => render_record(out, pad, record, head_width),
                    other => out.push_str(&format!("{pad}  • {}\n", format_ir_value(other))),
                }
            }
            out.push('\n');
        }
        Value::Map(map) => {
            out.push_str(&format!("{pad}{}\n", heading(&title)));
            match string_table(map) {
                Some(rows) => {
                    let style = if key == "aliases" {
                        cmd_style()
                    } else {
                        arg_style()
                    };
                    render_table(out, pad, &rows, style);
                }
                None => {
                    out.push_str(&render_body(map, &format!("{pad}  "), None));
                    out.push('\n');
                }
            }
            out.push('\n');
        }
        Value::String(s) => out.push_str(&format!("{pad}{}: {s}\n\n", heading(&title))),
        other => out.push_str(&format!(
            "{pad}{}: {}\n\n",
            heading(&title),
            format_ir_value(other)
        )),
    }
}

/// The field that heads a record, and its text.
fn record_head(record: &BTreeMap<String, Value>) -> Option<(&'static str, &str)> {
    HEAD_FIELDS
        .iter()
        .find_map(|field| match record.get(*field) {
            Some(Value::String(s)) => Some((*field, s.as_str())),
            _ => None,
        })
}

/// One record: its head (with its description beside it when the head is
/// narrow), then every other field beneath — strings as `field: text`,
/// lists of strings as command lines.
fn render_record(out: &mut String, pad: &str, record: &BTreeMap<String, Value>, width: usize) {
    let head = record_head(record);
    let description = match record.get("description") {
        Some(Value::String(d)) => Some(d.as_str()),
        _ => None,
    };
    match (head, description) {
        (Some((_, head)), Some(desc)) if head.chars().count() <= KEY_WIDTH => {
            let fill = " ".repeat(width.saturating_sub(head.chars().count()));
            out.push_str(&format!(
                "{pad}  {}{fill}  {desc}\n",
                cmd_style().paint(head)
            ));
        }
        (Some((_, head)), desc) => {
            out.push_str(&format!("{pad}  {}\n", cmd_style().paint(head)));
            if let Some(desc) = desc {
                out.push_str(&format!("{pad}      {}\n", dim().paint(desc)));
            }
        }
        (None, Some(desc)) => out.push_str(&format!("{pad}  • {desc}\n")),
        (None, None) => out.push_str(&format!("{pad}  •\n")),
    }
    let head_field = head.map(|(field, _)| field);
    for (field, value) in record {
        if Some(field.as_str()) == head_field || field == "description" {
            continue;
        }
        // A command's syntax already spells its name.
        if field == "name" && head_field == Some("syntax") {
            continue;
        }
        match value {
            Value::String(s) => out.push_str(&format!("{pad}      {}: {s}\n", dim().paint(field))),
            Value::Array(lines) => {
                for line in lines {
                    let line = match line {
                        Value::String(s) => command_line(s),
                        other => format_ir_value(other),
                    };
                    out.push_str(&format!("{pad}      {line}\n"));
                }
            }
            other => out.push_str(&format!(
                "{pad}      {}: {}\n",
                dim().paint(field),
                format_ir_value(other)
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::strip_ansi_codes;
    use crate::store_context::StoreContext;
    use collection_literals::btree;
    use structfs_core_store::{path, Path, PathComponent};

    fn s(text: &str) -> Value {
        Value::from(text)
    }

    /// The text a renderer must show for a document: every string leaf,
    /// and the keys of every `{key: text}` table. Record field names and
    /// section keys are structure, not content.
    fn shown_texts(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(s) => out.push(s.clone()),
            Value::Array(items) => items.iter().for_each(|item| shown_texts(item, out)),
            Value::Map(map) => {
                for value in map.values() {
                    if let Value::Map(table) = value {
                        if string_table(table).is_some() {
                            out.extend(table.keys().cloned());
                        }
                    }
                    shown_texts(value, out);
                }
            }
            other => out.push(strip_ansi_codes(&format_ir_value(other))),
        }
    }

    fn assert_renders_everything(doc: &Value, path: &str) -> String {
        let plain = strip_ansi_codes(&format_help_value_with_path(doc, path));
        let mut texts = Vec::new();
        shown_texts(doc, &mut texts);
        for text in texts {
            assert!(
                plain.contains(&text),
                "{path}: `{text}` missing from\n{plain}"
            );
        }
        plain
    }

    /// Every default mount's real docs — each topic `read /ctx/help`
    /// lists, and each child section a topic names — renders every word
    /// it holds.
    #[test]
    fn every_default_mounts_real_docs_render_completely() {
        let mut ctx = StoreContext::new();
        let Some(Value::Map(topics)) = ctx.read(&path!("ctx/help")).unwrap() else {
            panic!("help topics");
        };
        let expected = [
            "ctx/repl",
            "ctx/http",
            "ctx/http_sync",
            "ctx/sys",
            "ctx/registers",
        ];
        for topic in expected {
            assert!(
                topics.contains_key(topic),
                "{topic} not indexed: {topics:?}"
            );
        }
        let mut rendered = BTreeMap::new();
        for topic in topics.keys() {
            let at = path!("ctx/help").child(PathComponent::encode(topic));
            let doc = ctx.read(&at).unwrap().unwrap();
            let shown = format!("/ctx/help/{topic}");
            let plain = assert_renders_everything(&doc, &shown);
            assert!(plain.contains(&shown), "{plain}");
            if let Some(Value::Array(children)) = doc.get(&path!("children")) {
                for child in children {
                    let Value::String(child) = child else {
                        panic!("child names are strings")
                    };
                    assert!(plain.contains(&format!("help {topic}/{child}")), "{plain}");
                    let at = Path::parse(&format!("ctx/help/{topic}/{child}")).unwrap();
                    let doc = ctx.read(&at).unwrap().unwrap();
                    let plain = assert_renders_everything(&doc, &format!("/{at}"));
                    rendered.insert(format!("{topic}/{child}"), plain);
                }
            }
            rendered.insert(topic.clone(), plain);
        }

        // The REPL's command reference lists every command's syntax and
        // summary, and every alias.
        let commands = &rendered["ctx/repl/commands"];
        for cmd in COMMANDS {
            assert!(commands.contains(cmd.summary), "{commands}");
            assert!(commands.contains(cmd.name), "{commands}");
            for alias in cmd.aliases {
                assert!(commands.contains(alias), "{commands}");
            }
        }
        // sys lists its subsystems and each one's operations.
        let sys = &rendered["ctx/sys"];
        for name in ["env", "time", "random", "proc", "fs"] {
            assert!(sys.contains(&format!("help ctx/sys/{name}")), "{sys}");
        }
        assert!(rendered["ctx/sys/fs"].contains("write fs/open"));
        // The brokers' paths and examples.
        for broker in ["ctx/http", "ctx/http_sync"] {
            assert!(rendered[broker].contains("write /"), "{}", rendered[broker]);
            assert!(rendered[broker].contains("Example"), "{}", rendered[broker]);
        }
        // Mount types and path rules.
        for (name, _) in crate::mounts::MountConfig::TYPES {
            assert!(rendered["ctx/repl/mounts"].contains(name));
        }
        assert!(rendered["ctx/repl/paths"].contains("Rules"));
    }

    #[test]
    fn format_help_lists_every_command_and_default_mount() {
        let help = strip_ansi_codes(&format_help());
        for cmd in COMMANDS {
            assert!(help.contains(cmd.name), "{} missing", cmd.name);
        }
        for mount in DEFAULT_MOUNTS {
            assert!(help.contains(&format!("/{}", mount.name)));
        }
        assert!(help.contains("@name"));
        assert!(help.contains("*@"));
    }

    #[test]
    fn shapes_render_at_every_indent() {
        let doc = Value::Map(btree! {
            "title".into() => s("Title"),
            "description".into() => s("Desc"),
            "nested".into() => Value::Map(btree! {"inner".into() => Value::Array(vec![s("deep")])}),
            "count".into() => Value::Integer(3),
            "note".into() => s("plain"),
            "a_very_long_table".into() => Value::Map(btree! {
                "a key far wider than the key column allows".into() => s("wide"),
                "k".into() => s("narrow"),
            }),
        });
        for (rendered, indent) in [
            (format_help_value(&doc, 0), ""),
            (format_help_value(&doc, 2), "    "),
        ] {
            let plain = strip_ansi_codes(&rendered);
            assert!(plain.starts_with(&format!("{indent}Title")), "{plain}");
            for text in [
                "Desc",
                "deep",
                "Count: 3",
                "Note: plain",
                "A very long table",
                "wide",
            ] {
                assert!(plain.contains(text), "{text} missing from {plain}");
            }
            assert!(plain.contains(&format!("\n{indent}Desc")), "{plain}");
        }
        // Sections come in reading order, unknown keys after.
        let plain = strip_ansi_codes(&format_help_value(
            &Value::Map(btree! {
                "zz".into() => s("last"),
                "commands".into() => Value::Array(vec![s("first")]),
            }),
            0,
        ));
        assert!(plain.find("first").unwrap() < plain.find("last").unwrap());
    }

    #[test]
    fn untitled_maps_scalars_and_arrays_render() {
        let untitled = Value::Map(btree! {"description".into() => s("D")});
        assert!(strip_ansi_codes(&format_help_value_with_path(&untitled, "/p")).starts_with("/p"));
        assert_eq!(format_help_value_with_path(&s("plain"), "/p"), "plain");
        let list = format_help_value(&Value::Array(vec![s("a"), Value::Integer(1)]), 1);
        let plain = strip_ansi_codes(&list);
        assert!(plain.contains("  • a") && plain.contains("1"), "{plain}");
        // Records without a head or description still render.
        let odd = Value::Map(btree! {"items".into() => Value::Array(vec![
            Value::Map(btree! {"extra".into() => Value::Bool(true)}),
            Value::Map(btree! {"description".into() => s("only words")}),
            Value::Integer(7),
        ])});
        let plain = strip_ansi_codes(&format_help_value(&odd, 0));
        for text in ["extra: true", "only words", "7"] {
            assert!(plain.contains(text), "{plain}");
        }
    }

    #[test]
    fn root_help_lists_topics() {
        let topics = Value::Map([("ctx/sys".to_string(), s("link"))].into());
        let plain = strip_ansi_codes(&format_help_root(&topics));
        assert!(plain.contains("Available Help Topics"));
        assert!(plain.contains("help ctx/sys"));
        let bare = strip_ansi_codes(&format_help_root(&Value::map()));
        assert!(!bare.contains("Available Help Topics"));
    }
}
