//! `describe`: the command table, the exit codes and the error codes as one
//! JSON document, for a caller that reads them rather than a person.

use bcsp_contracts::FilterFieldId;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};

use crate::cli::output::{CLI_CONTRACT, ErrorCode, ExitStatus, Payload, RELEASE, Response};
use crate::cli::spec::{self, CommandSpec, EnumValue, OptionSpec, PositionalSpec, ValueKind};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Description {
    cli_contract: u32,
    release: &'static str,
    invocation: InvocationDoc,
    global_options: Vec<ArgumentDoc>,
    commands: Vec<CommandDoc>,
    exit_codes: Vec<ExitCodeDoc>,
    desired_watch_outcomes: Vec<MutationOutcomeDoc>,
    error_codes: Vec<ErrorCodeDoc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MutationOutcomeDoc {
    outcome: crate::DesiredWatchOutcomeV1,
    http_status: u16,
    exit_code: u8,
    next_action: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InvocationDoc {
    executable: &'static str,
    usage: &'static str,
    no_arguments: &'static str,
    options: &'static str,
    durations: &'static str,
    keys: &'static str,
    help: &'static str,
    stdout: &'static str,
    data: &'static str,
    stderr: &'static str,
    encoding: &'static str,
    instance: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArgumentDoc {
    name: &'static str,
    positional: bool,
    kind: &'static str,
    value_name: Option<&'static str>,
    required: bool,
    repeatable: bool,
    default: Option<&'static str>,
    /// The names of an enumeration's values; `null` for any other kind.
    values: Option<Vec<&'static str>>,
    /// Each value of an enumeration with the other spellings accepted for
    /// it; `null` for any other kind.
    value_aliases: Option<AliasesDoc>,
    min: Option<&'static str>,
    max: Option<&'static str>,
    filter_field_id: Option<FilterFieldId>,
    description: &'static str,
}

/// `{"value": ["ALIAS", ...], ...}` in table order.
struct AliasesDoc(&'static [EnumValue]);

impl Serialize for AliasesDoc {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for value in self.0 {
            map.serialize_entry(value.name, value.aliases)?;
        }
        map.end()
    }
}

fn aliases_doc(kind: ValueKind) -> Option<AliasesDoc> {
    kind.values().map(AliasesDoc)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CommandDoc {
    path: String,
    #[serde(skip_serializing_if = "<[&str]>::is_empty")]
    constraints: &'static [&'static str],
    phase: &'static str,
    summary: &'static str,
    description: &'static [&'static str],
    usage: String,
    arguments: Vec<ArgumentDoc>,
    global_options: &'static [&'static str],
    output_format: &'static str,
    output: &'static str,
    maps_to: &'static [&'static str],
    examples: &'static [&'static str],
    error_codes: Vec<ErrorRefDoc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorRefDoc {
    code: &'static str,
    code_set: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExitCodeDoc {
    code: u8,
    name: &'static str,
    next_action: &'static str,
    http_statuses: &'static [u16],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorCodeDoc {
    code: &'static str,
    source: &'static str,
    code_set: &'static str,
    http_status: Option<u16>,
    exit_code: u8,
    retryable: bool,
    hint: &'static str,
}

const INVOCATION: InvocationDoc = InvocationDoc {
    executable: "RBCSP.exe",
    usage: "RBCSP.exe <command> [arguments] [options]",
    no_arguments: "Running RBCSP.exe with no arguments starts the RBCSP service, opens a browser \
                   and keeps running; that is not a command-line call.",
    options: "Options follow the command, written --name value or --name=value. A repeatable \
              option may be given several times and its values add up. Enumerated values ignore \
              case. -- ends the options.",
    durations: "A duration is a whole number and one unit, s, m or h: 90s, 10m, 2h.",
    keys: "TERM is a term ID such as 92026, current or next as the instance's term window names \
           them, or a season and year such as fall-2026. CAMPUS is read in upper case. A section \
           is written TERM/CAMPUS/INDEX, such as 92026/NB/09223, and a course \
           TERM/CAMPUS/COURSE, such as 92026/NB/01:198:111.",
    help: "RBCSP.exe help [COMMAND...] prints text help; -h or --help after a command prints the \
           help of that command.",
    stdout: "watch events and watch wait --stream emit JSON Lines ending with the usual envelope. Other JSON commands write one document and a line feed: {cliContract, ok: \
             true, command, data, meta} on success, {cliContract, ok: false, command, error, \
             data?, meta} on failure. ok is true exactly when the exit code is 0. Two commands \
             succeed with other output: help writes text, and serve writes the console text of \
             the instance it runs. Both still answer a usage error with a JSON document.",
    data: "In data, a field whose value is not known is null and named in the unknownFields of \
           the object that holds it; an object without unknownFields of its own, such as open or \
           permission, has its unknown fields named with their path in the object around it, as \
           open.observedAt. A null field not named there is one the source leaves empty. An \
           enumerated field such as modality, synchronicity or prerequisite may instead hold a \
           value of its own such as UNKNOWN, UNKNOWN_CONFLICT or UNSPECIFIED, which is how the \
           source states that it does not know; such a value is not named in unknownFields. \
           Every open status carries state, observedAt, freshUntil, uncertainty and source, and \
           freshAtEvaluation, which is true only while freshUntil is later than \
           meta.evaluatedAt. A list that --max-bytes shortened loses whole items from its end \
           and says so in truncated: {returned, omitted, reason: MAX_BYTES}. meta.view is the \
           view of a command with --view: summary keeps the fields a caller needs, full is the \
           instance's data unchanged.",
    stderr: "Empty unless --verbose is given; its text is not part of the interface.",
    encoding: "Characters outside ASCII are written as \\uXXXX escapes unless --utf8 is given. \
               Lines end with a line feed. Times are RFC 3339 in UTC.",
    instance: "Commands that need the instance read data\\rbcsp.instance.lock next to RBCSP.exe, \
               the record of this package, and use the instance at the address it names. A reported installation digest must match the canonical package directory. Legacy instances without the digest allow compatible reads and report INSTANCE_RELEASE_MISMATCH.",
};

pub(super) fn run() -> Response {
    Response::success(Payload::plain(description()))
}

pub(crate) fn description() -> Description {
    Description {
        cli_contract: CLI_CONTRACT,
        release: RELEASE,
        invocation: INVOCATION,
        global_options: spec::accepted_global_options().map(option_doc).collect(),
        commands: spec::commands().iter().map(command_doc).collect(),
        desired_watch_outcomes: {
            use crate::DesiredWatchOutcomeV1::*;
            [
                (Committed, 0, "Use the committed state."),
                (
                    StaleGeneration,
                    6,
                    "Read the authority again before retrying.",
                ),
                (StaleRevision, 6, "Read the row again before retrying."),
                (AuthorityFull, 6, "Retry the same mutation ID."),
                (LimitExceeded, 4, "Reduce the watch list."),
                (
                    MutationIdConflict,
                    4,
                    "Read the authority before another mutation.",
                ),
            ]
            .into_iter()
            .map(|(outcome, exit_code, next_action)| MutationOutcomeDoc {
                outcome,
                http_status: outcome.http_status(),
                exit_code,
                next_action,
            })
            .collect()
        },
        exit_codes: ExitStatus::ALL
            .iter()
            .map(|exit| ExitCodeDoc {
                code: exit.code(),
                name: exit.name(),
                next_action: exit.next_action(),
                http_statuses: exit.http_statuses(),
            })
            .collect(),
        error_codes: ErrorCode::all()
            .map(|code| ErrorCodeDoc {
                code: code.wire_name(),
                source: code.source(),
                code_set: code.code_set(),
                http_status: code.http_status(),
                exit_code: code.exit().code(),
                retryable: code.retryable(),
                hint: code.hint(),
            })
            .collect(),
    }
}

fn option_doc(option: &'static OptionSpec) -> ArgumentDoc {
    ArgumentDoc {
        name: option.name,
        positional: false,
        kind: option.kind.name(),
        value_name: option.value_name,
        required: option.required,
        repeatable: option.repeatable,
        default: option.default,
        values: option.kind.value_names(),
        value_aliases: aliases_doc(option.kind),
        min: option.min,
        max: option.max,
        filter_field_id: option.filter_field,
        description: option.description,
    }
}

fn positional_doc(positional: &'static PositionalSpec) -> ArgumentDoc {
    ArgumentDoc {
        name: positional.name,
        positional: true,
        kind: positional.kind.name(),
        value_name: Some(positional.name),
        required: positional.required,
        repeatable: positional.repeatable,
        default: None,
        values: positional.kind.value_names(),
        value_aliases: aliases_doc(positional.kind),
        min: None,
        max: None,
        filter_field_id: None,
        description: positional.description,
    }
}

fn command_doc(command: &'static CommandSpec) -> CommandDoc {
    CommandDoc {
        path: command.path(),
        constraints: command.constraints(),
        phase: command.phase,
        summary: command.summary,
        description: command.description,
        usage: command.usage(),
        arguments: command
            .positionals
            .iter()
            .map(positional_doc)
            .chain(command.options.iter().map(option_doc))
            .collect(),
        global_options: command.global_options,
        output_format: command.output_format.name(),
        output: command.output,
        maps_to: command.maps_to,
        examples: command.examples,
        error_codes: command
            .error_codes
            .iter()
            .map(|code| ErrorRefDoc {
                code: code.wire_name(),
                code_set: code.code_set(),
            })
            .collect(),
    }
}
