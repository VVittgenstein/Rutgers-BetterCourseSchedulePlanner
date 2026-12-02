//! `help`: the command table as English text.

use super::Outcome;
use crate::cli::Invocation;
use crate::cli::args::{command_candidates, unknown_command};
use crate::cli::output::{CLI_CONTRACT, ErrorCode, ExitStatus, RELEASE, Response};
use crate::cli::spec::{self, CommandSpec, OptionSpec, ValueKind};

/// Where text is wrapped. The first line, which says what running with no
/// arguments does, and the calls of Typical tasks are kept whole so each is
/// one line however it is read.
const WIDTH: usize = 79;

/// The indent of a call under Typical tasks.
const CALL_INDENT: &str = "    ";

const NO_ARGUMENTS: &str = "Running RBCSP.exe with no arguments starts the RBCSP service, opens a browser and keeps running.";

const OPTION_SYNTAX: &str = "Options follow the command, written --name value or --name=value. \
     A repeatable option may be given several times and its values add up. Enumerated values \
     ignore case. A duration is a whole number and one unit, s, m or h: 90s, 10m, 2h.";

const KEYS: &str = "TERM is a term ID such as 92026, current or next as the instance's term \
     window names them, or a season and year such as fall-2026. CAMPUS is read in upper case. \
     A section is written TERM/CAMPUS/INDEX, such as 92026/NB/09223, and a course \
     TERM/CAMPUS/COURSE, such as 92026/NB/01:198:111.";

const DATA: &str = "In data, a field whose value is not known is null and named in the \
     unknownFields of the object that holds it; an object without unknownFields of its own, such \
     as open or permission, has its unknown fields named with their path in the object around \
     it, as open.observedAt. A null field not named there is one the source leaves empty. An \
     enumerated field such as modality, synchronicity or prerequisite may instead hold a value \
     of its own such as UNKNOWN, UNKNOWN_CONFLICT or UNSPECIFIED, which is how the source states \
     that it does not know; such a value is not named in unknownFields. Every open status carries \
     state, observedAt, freshUntil, uncertainty and source, and freshAtEvaluation, which is true \
     only while freshUntil is later than meta.evaluatedAt. A list that --max-bytes shortened \
     loses whole items from its end and says so in truncated.";

const OUTPUT: &str = "A JSON command ends with one result document and a line feed. watch events and watch wait --stream write preceding events as JSON Lines: \
     {\"cliContract\":1,\"ok\":true,\"command\":...,\"data\":...,\"meta\":...} on success, and \
     {\"cliContract\":1,\"ok\":false,\"command\":...,\"error\":...,\"meta\":...} on failure, \
     where error has code, retryable, hint and details. help succeeds with text and serve with \
     the console text of the instance it runs; both still answer a usage error with a JSON \
     document. stderr stays empty unless --verbose is given. Characters outside ASCII are \
     written as \\uXXXX escapes unless --utf8 is given.";

const TYPICAL_TASKS: &[(&str, &str)] = &[
    (
        "See which terms the instance offers and whether their data is ready:",
        "RBCSP.exe service status",
    ),
    (
        "Find a subject code:",
        "RBCSP.exe catalog subjects --term current --campus NB --query computer",
    ),
    (
        "Find open sections of a subject that fit a free afternoon:",
        "RBCSP.exe sections search --term current --campus NB --subject <CODE> \
         --course-number-band 300 --open-status open --available TUE@12:00-18:00",
    ),
    (
        "Look at one section:",
        "RBCSP.exe sections show <TERM>/NB/<INDEX>",
    ),
    (
        "Ask whether sections have open seats now:",
        "RBCSP.exe open status <TERM>/NB/<INDEX> <TERM>/NB/<INDEX>",
    ),
    (
        "See whether an instance is running:",
        "RBCSP.exe instance status",
    ),
    (
        "Start one before a series of commands:",
        "RBCSP.exe instance start",
    ),
    ("Stop it when the work is done:", "RBCSP.exe instance stop"),
    (
        "Keep one running from a background job:",
        "RBCSP.exe serve --headless --idle-exit 2h",
    ),
    (
        "Read every command, option and error as JSON:",
        "RBCSP.exe describe",
    ),
];

const TYPICAL_TASKS_NOTE: &str = "The first command that needs the instance starts one when \
     none is running, and that start counts toward its --timeout. In a new package the instance \
     first lists the terms and campuses Rutgers offers, and a command waits for that within \
     --wait-ready. With a term and a subject code already known, one sections search is enough. \
     --open-status open also keeps, with match UNCERTAIN, sections whose open status is not \
     fresh or not certain: a section has open seats by the instance's evidence only when its \
     match.outcome is MATCH, its open.state is OPEN and open.freshAtEvaluation is true. Each call \
     above is one line.";

pub(super) fn run(invocation: &Invocation<'_>) -> Outcome {
    let topic: Vec<&str> = invocation
        .args
        .positionals()
        .iter()
        .map(String::as_str)
        .collect();
    if topic.is_empty() {
        return Outcome::Text(overview());
    }
    if let Some(command) = spec::command_by_words(&topic) {
        return Outcome::Text(command_help(command));
    }
    if let [noun] = topic.as_slice()
        && !spec::commands_of_noun(noun).is_empty()
    {
        return Outcome::Text(noun_help(noun));
    }
    let typed = topic.join(" ");
    let candidates = match topic.as_slice() {
        [noun, verb, ..] if !spec::commands_of_noun(noun).is_empty() => {
            crate::cli::args::candidates(
                verb,
                spec::commands_of_noun(noun)
                    .iter()
                    .map(|command| command.words[1]),
            )
            .into_iter()
            .map(|candidate| format!("{noun} {candidate}"))
            .collect()
        }
        _ => command_candidates(topic[0]),
    };
    Outcome::Document(Response::failure(unknown_command(&typed, &candidates)))
}

/// The help of every command.
pub(crate) fn overview() -> String {
    let mut text = String::new();
    text.push_str(NO_ARGUMENTS);
    text.push_str("\n\n");
    paragraph(
        &mut text,
        &format!("RBCSP command line, release {RELEASE}, CLI contract {CLI_CONTRACT}."),
        0,
    );
    text.push('\n');
    text.push_str("Usage:\n");
    text.push_str("  RBCSP.exe <command> [arguments] [options]\n");
    text.push_str("  RBCSP.exe help [COMMAND...]\n\n");
    text.push_str("Commands:\n");
    rows(
        &mut text,
        spec::commands()
            .iter()
            .map(|command| (command.path(), command.summary.to_owned())),
        2,
    );
    text.push('\n');
    paragraph(&mut text, OPTION_SYNTAX, 0);
    text.push('\n');
    paragraph(&mut text, KEYS, 0);
    text.push('\n');
    text.push_str("Global options (the help of each command lists the ones it accepts):\n");
    rows(
        &mut text,
        spec::accepted_global_options().map(|option| (option_label(option), option_text(option))),
        2,
    );
    text.push('\n');
    text.push_str("Output:\n");
    paragraph(&mut text, OUTPUT, 2);
    text.push('\n');
    paragraph(&mut text, DATA, 2);
    text.push('\n');
    text.push_str("Exit codes:\n");
    rows(
        &mut text,
        ExitStatus::ALL.iter().map(|exit| {
            (
                format!("{}  {}", exit.code(), exit.name()),
                exit.next_action().to_owned(),
            )
        }),
        2,
    );
    text.push('\n');
    text.push_str("Typical tasks:\n");
    for (task, call) in TYPICAL_TASKS {
        text.push_str(&format!("  {task}\n"));
        // Whole, however long: a call copied line by line must stay one
        // command.
        text.push_str(&format!("{CALL_INDENT}{call}\n"));
    }
    text.push('\n');
    paragraph(&mut text, TYPICAL_TASKS_NOTE, 0);
    text.push('\n');
    paragraph(
        &mut text,
        "RBCSP.exe help <command> prints the options of one command. RBCSP.exe describe prints \
         all of this, and every error code, as JSON.",
        0,
    );
    text
}

/// The help of one command.
pub(crate) fn command_help(command: &CommandSpec) -> String {
    let mut text = String::new();
    text.push_str(&command.usage());
    text.push_str("\n\n");
    paragraph(&mut text, command.summary, 0);
    for description in command.description.iter().chain(command.constraints()) {
        text.push('\n');
        paragraph(&mut text, description, 0);
    }
    if !command.positionals.is_empty() {
        text.push_str("\nArguments:\n");
        rows(
            &mut text,
            command.positionals.iter().map(|positional| {
                let mut label = positional.name.to_owned();
                if positional.repeatable {
                    label.push_str("...");
                }
                let mut description = positional.description.to_owned();
                if !positional.required {
                    description.push_str(" Optional.");
                }
                description.push_str(&values_text(positional.kind));
                (label, description)
            }),
            2,
        );
    }
    if !command.options.is_empty() {
        text.push_str("\nOptions:\n");
        rows(
            &mut text,
            command
                .options
                .iter()
                .map(|option| (option_label(option), option_text(option))),
            2,
        );
    }
    if !command.global_options.is_empty() {
        text.push_str("\nGlobal options:\n");
        rows(
            &mut text,
            command
                .global_options
                .iter()
                .filter_map(|name| spec::global_option(name))
                .map(|option| (option_label(option), option_text(option))),
            2,
        );
    }
    text.push_str("\nOutput:\n");
    paragraph(&mut text, command.output, 2);
    text.push_str("\nMaps to:\n");
    for line in command.maps_to {
        paragraph_with_marker(&mut text, line, 2);
    }
    text.push_str("\nExamples:\n");
    for example in command.examples {
        text.push_str("  ");
        text.push_str(example);
        text.push('\n');
    }
    text.push_str("\nError codes:\n");
    rows(
        &mut text,
        command
            .error_codes
            .iter()
            .map(|code| (error_label(*code), error_text(*code))),
        2,
    );
    text
}

/// The help of a noun such as `instance`: its commands.
pub(crate) fn noun_help(noun: &str) -> String {
    let commands = spec::commands_of_noun(noun);
    let verbs: Vec<&str> = commands.iter().map(|command| command.words[1]).collect();
    let mut text = format!("RBCSP.exe {noun} <{}> [options]\n\n", verbs.join("|"));
    text.push_str("Commands:\n");
    rows(
        &mut text,
        commands
            .iter()
            .map(|command| (command.path(), command.summary.to_owned())),
        2,
    );
    text.push('\n');
    paragraph(
        &mut text,
        &format!("RBCSP.exe help {noun} <command> prints the options of one command."),
        0,
    );
    text
}

fn option_label(option: &OptionSpec) -> String {
    match option.value_name {
        Some(value) => format!("{} {value}", option.name),
        None => option.name.to_owned(),
    }
}

/// ` One of a, b.` for an enumeration, with ` Also accepted: A for a.` when
/// a value has other spellings; nothing for any other kind.
fn values_text(kind: ValueKind) -> String {
    let Some(values) = kind.values() else {
        return String::new();
    };
    let names: Vec<&str> = values.iter().map(|value| value.name).collect();
    let mut text = match kind {
        ValueKind::EnumList(_) => {
            format!(" One or more of {}, separated by commas.", names.join(", "))
        }
        _ => format!(" One of {}.", names.join(", ")),
    };
    let aliases: Vec<String> = values
        .iter()
        .flat_map(|value| {
            value
                .aliases
                .iter()
                .map(move |alias| format!("{alias} for {}", value.name))
        })
        .collect();
    if !aliases.is_empty() {
        text.push_str(&format!(" Also accepted: {}.", aliases.join(", ")));
    }
    text
}

fn option_text(option: &OptionSpec) -> String {
    let mut text = option.description.to_owned();
    if option.required {
        text.push_str(" Required.");
    }
    text.push_str(&values_text(option.kind));
    if let Some(default) = option.default {
        text.push_str(&format!(" Default {default}."));
    }
    match (option.min, option.max) {
        (Some(min), Some(max)) => text.push_str(&format!(" From {min} to {max}.")),
        (Some(min), None) => text.push_str(&format!(" At least {min}.")),
        (None, Some(max)) => text.push_str(&format!(" At most {max}.")),
        (None, None) => {}
    }
    if option.repeatable {
        text.push_str(" Repeatable.");
    }
    if let Some(field) = option.filter_field {
        text.push_str(&format!(" Filter {}.", field.wire_name()));
    }
    text
}

fn error_label(code: ErrorCode) -> String {
    match code {
        ErrorCode::Cli(_) => code.wire_name().to_owned(),
        ErrorCode::Shared(_) | ErrorCode::Local(_) => {
            format!(
                "{} ({})",
                code.wire_name(),
                code.code_set().to_ascii_lowercase()
            )
        }
    }
}

fn error_text(code: ErrorCode) -> String {
    format!("Exit {}. {}", code.exit().code(), code.hint())
}

/// Words of `text` in lines of at most [`WIDTH`] columns, each indented by
/// `indent`.
fn wrap(text: &str, first_indent: usize, indent: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = " ".repeat(first_indent);
    let mut empty = true;
    for word in text.split_whitespace() {
        if !empty && line.len() + 1 + word.len() > WIDTH {
            lines.push(std::mem::replace(&mut line, " ".repeat(indent)));
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        line.push_str(word);
        empty = false;
    }
    if !empty {
        lines.push(line);
    }
    lines
}

fn paragraph(text: &mut String, paragraph: &str, indent: usize) {
    for line in wrap(paragraph, indent, indent) {
        text.push_str(&line);
        text.push('\n');
    }
}

fn paragraph_with_marker(text: &mut String, paragraph: &str, indent: usize) {
    let marked = format!("- {paragraph}");
    for line in wrap(&marked, indent, indent + 2) {
        text.push_str(&line);
        text.push('\n');
    }
}

/// Two columns: each label padded to the widest, each description wrapped
/// beside it. A label too wide for that layout gets its description on the
/// lines below, indented a little further than the label.
fn rows(text: &mut String, rows: impl Iterator<Item = (String, String)>, indent: usize) {
    const LABEL_LIMIT: usize = 30;
    let rows: Vec<(String, String)> = rows.collect();
    let width = rows
        .iter()
        .map(|(label, _)| label.len())
        .filter(|width| *width <= LABEL_LIMIT)
        .max()
        .unwrap_or(0);
    let column = indent + width + 2;
    for (label, description) in rows {
        if label.len() > width {
            text.push_str(&" ".repeat(indent));
            text.push_str(&label);
            text.push('\n');
            for line in wrap(&description, indent + 4, indent + 4) {
                text.push_str(&line);
                text.push('\n');
            }
            continue;
        }
        let mut lines = wrap(&description, column, column).into_iter();
        let first = lines.next().unwrap_or_default();
        let mut line = format!("{}{label}", " ".repeat(indent));
        line.push_str(&" ".repeat(column - line.len()));
        line.push_str(first.trim_start());
        text.push_str(line.trim_end());
        text.push('\n');
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_line_says_what_running_without_arguments_does() {
        let text = overview();
        let first = text.lines().next().unwrap();
        assert_eq!(first, NO_ARGUMENTS);
        assert!(first.contains("no arguments") && first.contains("opens a browser"));
        assert!(text.contains("Typical tasks:"));
    }

    #[test]
    fn help_names_every_command_and_wraps_its_lines() {
        let text = overview();
        for command in spec::commands() {
            assert!(
                text.contains(&format!("  {} ", command.path())),
                "{}",
                command.path()
            );
            let help = command_help(command);
            assert!(help.starts_with(&command.usage()), "{}", command.path());
            for line in help.lines() {
                // Keep complete executable examples on a single copyable line.
                if !command.examples.contains(&line.trim()) {
                    assert!(line.len() <= WIDTH, "{}: {line}", command.path());
                }
                assert!(!line.ends_with(' '), "{}: {line:?}", command.path());
            }
        }
        // Every call of Typical tasks is on a line of its own, whole; every
        // other line after the first is wrapped.
        let calls: Vec<String> = TYPICAL_TASKS
            .iter()
            .map(|(_, call)| format!("{CALL_INDENT}{call}"))
            .collect();
        for call in &calls {
            assert!(
                text.lines().any(|line| line == call.as_str()),
                "{call} is not one line"
            );
        }
        for line in text.lines().skip(1) {
            if calls.iter().any(|call| call == line) {
                continue;
            }
            assert!(line.len() <= WIDTH, "{line}");
            assert!(!line.ends_with(' '), "{line:?}");
        }
        assert!(noun_help("instance").starts_with("RBCSP.exe instance <status|start|stop>"));
    }

    /// Every call of Typical tasks is a command line the parser accepts,
    /// with its placeholders written as a caller would fill them in: an
    /// option renamed or removed fails here, not in a caller's hands.
    #[test]
    fn every_typical_task_is_a_command_line_the_parser_accepts() {
        for (task, call) in TYPICAL_TASKS {
            let line = call
                .replace("<CODE>", "198")
                .replace("<TERM>", "92026")
                .replace("<INDEX>", "09223");
            assert!(!line.contains('<'), "{task} {call}: a placeholder is left");
            let words: Vec<String> = line
                .strip_prefix("RBCSP.exe ")
                .unwrap_or_else(|| panic!("{call} starts with RBCSP.exe"))
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let (command, rest) = crate::cli::args::resolve(words)
                .unwrap_or_else(|error| panic!("{call}: {error:?}"));
            assert_ne!(command.id, spec::CommandId::Help, "{call}");
            crate::cli::args::parse(command, rest)
                .unwrap_or_else(|error| panic!("{call}: {error:?}"));
        }
    }

    #[test]
    fn an_enumeration_lists_its_values_and_their_other_spellings() {
        const MODES: ValueKind = ValueKind::Enum(&[
            spec::EnumValue {
                name: "in-person",
                aliases: &["IN_PERSON"],
            },
            spec::EnumValue::plain("online"),
        ]);
        const VIEWS: ValueKind = ValueKind::Enum(&[
            spec::EnumValue::plain("summary"),
            spec::EnumValue::plain("full"),
        ]);
        assert_eq!(
            values_text(MODES),
            " One of in-person, online. Also accepted: IN_PERSON for in-person."
        );
        assert_eq!(values_text(VIEWS), " One of summary, full.");
        assert_eq!(values_text(ValueKind::Duration), "");
    }

    #[test]
    fn wrapping_keeps_every_word_and_the_indent() {
        let lines = wrap(&"word ".repeat(40), 4, 6);
        assert!(lines.len() > 1);
        assert!(lines[0].starts_with("    word"));
        assert!(lines[1].starts_with("      word"));
        assert_eq!(
            lines
                .iter()
                .map(|line| line.split_whitespace().count())
                .sum::<usize>(),
            40
        );
    }
}
