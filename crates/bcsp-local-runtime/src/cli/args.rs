//! The hand-written argument parser.
//!
//! It reads the command table in [`super::spec`], so an option exists for the
//! parser exactly when help and describe list it. Every value is checked here,
//! before anything is sent to an instance: a command line that cannot be
//! right ends with exit 2 and nothing else happens.

use std::ffi::OsString;
use std::time::Duration;

use bcsp_contracts::{AvailabilityWindowV1, CampusCode, CreditRangeV1};

use super::input::{self, CourseKeyArg, SectionKeyArg, TermArg};
use super::output::{CliError, CliErrorCode, detail_argument, detail_candidates};
use super::spec::{self, CommandId, CommandSpec, EnumValue, OptionSpec, ValueKind};

/// A value as parsed from the command line or from a default in the table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Value {
    Flag,
    Uuid(bcsp_contracts::TraceId),
    Duration(Duration),
    Integer(u64),
    /// The canonical spelling from the table.
    Enum(&'static str),
    /// Canonical spellings from the table, each once, in the order given.
    EnumList(Vec<&'static str>),
    Text(String),
    Term(TermArg),
    Campus(CampusCode),
    SectionKey(SectionKeyArg),
    CourseKey(CourseKeyArg),
    Credits(CreditRangeV1),
    Window(AvailabilityWindowV1),
}

/// A command line that named a command and passed its checks.
pub(crate) struct ParsedArgs {
    spec: &'static CommandSpec,
    /// The positional arguments as typed.
    positionals: Vec<String>,
    /// The same arguments read by the kind their table entry gives, one for
    /// one.
    positional_values: Vec<Value>,
    /// Every option given, in order. A repeatable option appears once per
    /// occurrence.
    given: Vec<(&'static OptionSpec, Value)>,
}

impl std::fmt::Debug for ParsedArgs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParsedArgs")
            .field("command", &self.spec.path())
            .field("positionals", &self.positionals)
            .field(
                "given",
                &self
                    .given
                    .iter()
                    .map(|(option, value)| (option.name, value))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ParsedArgs {
    pub(crate) const fn spec(&self) -> &'static CommandSpec {
        self.spec
    }

    pub(crate) fn positionals(&self) -> &[String] {
        &self.positionals
    }

    /// The positional arguments as their kinds read them: an enumerated one
    /// in the table's spelling, whichever of its spellings was typed.
    pub(crate) fn positional_values(&self) -> &[Value] {
        &self.positional_values
    }

    /// The value given last for `name`, or its default; `None` when neither
    /// exists.
    pub(crate) fn last(&self, name: &str) -> Option<Value> {
        let given = self
            .given
            .iter()
            .rev()
            .find(|(option, _)| option.name == name);
        match given {
            Some((_, value)) => Some(value.clone()),
            None => self
                .spec
                .option(name)
                .and_then(|option| option.default)
                .map(|_| self.single(name)),
        }
    }

    /// Every value given for option `name`, in the order given; empty when
    /// it was not given. A repeatable option is read this way, since its
    /// values add up.
    pub(crate) fn values(&self, name: &str) -> Vec<&Value> {
        self.given
            .iter()
            .filter(|(option, _)| option.name == name)
            .map(|(_, value)| value)
            .collect()
    }

    /// Whether the command accepts `name`, as its own option or a global one.
    pub(crate) fn accepts(&self, name: &str) -> bool {
        self.spec.option(name).is_some()
    }

    /// Whether flag `name` was given. A flag the command does not accept is
    /// reported as absent, which is what a caller asking about an output
    /// option such as `--pretty` wants.
    pub(crate) fn flag(&self, name: &str) -> bool {
        self.given
            .iter()
            .any(|(option, value)| option.name == name && *value == Value::Flag)
    }

    /// The duration given for `name`, or its default.
    ///
    /// # Panics
    ///
    /// When the command does not declare `name` with a duration default:
    /// that is a mistake in the code reading the option, not in the command
    /// line, and the command-line entry turns the panic into an INTERNAL
    /// document.
    pub(crate) fn duration(&self, name: &str) -> Duration {
        match self.single(name) {
            Value::Duration(value) => value,
            other => panic!("option {name} is not a duration: {other:?}"),
        }
    }

    /// The integer given for `name`, or its default. Panics like
    /// [`Self::duration`].
    pub(crate) fn integer(&self, name: &str) -> u64 {
        match self.single(name) {
            Value::Integer(value) => value,
            other => panic!("option {name} is not an integer: {other:?}"),
        }
    }

    /// The value of enumerated option `name` in the table's spelling, or
    /// its default. Panics like [`Self::duration`].
    pub(crate) fn choice(&self, name: &str) -> &'static str {
        match self.single(name) {
            Value::Enum(value) => value,
            other => panic!("option {name} is not enumerated: {other:?}"),
        }
    }

    /// The term given for `name`. Panics like [`Self::duration`].
    pub(crate) fn term(&self, name: &str) -> TermArg {
        match self.single(name) {
            Value::Term(term) => term,
            other => panic!("option {name} is not a term: {other:?}"),
        }
    }

    /// The text given last for `name`; `None` when it was not given.
    /// Panics when `name` is not a text option.
    pub(crate) fn text(&self, name: &str) -> Option<String> {
        match self.last(name) {
            None => None,
            Some(Value::Text(text)) => Some(text),
            Some(other) => panic!("option {name} is not text: {other:?}"),
        }
    }

    /// The credit range given for `name`; `None` when it was not given.
    /// Panics when `name` is not a credit range.
    pub(crate) fn credits(&self, name: &str) -> Option<CreditRangeV1> {
        match self.last(name) {
            None => None,
            Some(Value::Credits(range)) => Some(range),
            Some(other) => panic!("option {name} is not a credit range: {other:?}"),
        }
    }

    /// Every text given for repeatable option `name`, in order.
    pub(crate) fn texts(&self, name: &str) -> Vec<String> {
        self.each(name, |value| match value {
            Value::Text(text) => Some(text.clone()),
            _ => None,
        })
    }

    /// Every whole number given for repeatable option `name`, in order.
    pub(crate) fn integers(&self, name: &str) -> Vec<u64> {
        self.each(name, |value| match value {
            Value::Integer(value) => Some(*value),
            _ => None,
        })
    }

    /// Every campus given for repeatable option `name`, in order.
    pub(crate) fn campuses(&self, name: &str) -> Vec<CampusCode> {
        self.each(name, |value| match value {
            Value::Campus(campus) => Some(campus.clone()),
            _ => None,
        })
    }

    /// Every window given for repeatable option `name`, in order.
    pub(crate) fn windows(&self, name: &str) -> Vec<AvailabilityWindowV1> {
        self.each(name, |value| match value {
            Value::Window(window) => Some(window.clone()),
            _ => None,
        })
    }

    /// Every enumerated value given for repeatable option `name`, in the
    /// table's spelling: one per occurrence, or every value of a
    /// comma-separated list, each once.
    pub(crate) fn choices(&self, name: &str) -> Vec<&'static str> {
        let mut chosen: Vec<&'static str> = Vec::new();
        for value in self.values(name) {
            let spellings = match value {
                Value::Enum(spelling) => vec![*spelling],
                Value::EnumList(spellings) => spellings.clone(),
                other => panic!("option {name} is not enumerated: {other:?}"),
            };
            for spelling in spellings {
                if !chosen.contains(&spelling) {
                    chosen.push(spelling);
                }
            }
        }
        chosen
    }

    /// `read` applied to every value of `name`. Panics when a value is not
    /// of the kind `read` takes: that is a mistake in the command's code.
    fn each<T>(&self, name: &str, read: impl Fn(&Value) -> Option<T>) -> Vec<T> {
        self.values(name)
            .into_iter()
            .map(|value| {
                read(value).unwrap_or_else(|| panic!("option {name} has a value {value:?}"))
            })
            .collect()
    }

    /// The last value given for a single-valued option, or its parsed
    /// default.
    fn single(&self, name: &str) -> Value {
        if let Some((_, value)) = self
            .given
            .iter()
            .rev()
            .find(|(option, _)| option.name == name)
        {
            return value.clone();
        }
        let option = self
            .spec
            .option(name)
            .unwrap_or_else(|| panic!("{} does not declare {name}", self.spec.path()));
        let default = option
            .default
            .unwrap_or_else(|| panic!("{name} has no default"));
        parse_value(option, default)
            .unwrap_or_else(|reason| panic!("the default of {name} does not parse: {reason}"))
    }
}

/// Converts the process arguments to text. An argument that is not valid
/// Unicode cannot name anything in the table.
pub(crate) fn text_arguments(arguments: Vec<OsString>) -> Result<Vec<String>, CliError> {
    arguments
        .into_iter()
        .enumerate()
        .map(|(index, argument)| {
            argument.into_string().map_err(|_| {
                CliError::cli(
                    CliErrorCode::UsageError,
                    format!("argument {} is not valid Unicode", index + 1),
                )
            })
        })
        .collect()
}

/// Finds the command the first words name, and returns it with the words
/// that follow.
///
/// `-h` or `--help` among those words, before a `--`, turns the call into the
/// help of the command named.
pub(crate) fn resolve(words: Vec<String>) -> Result<(&'static CommandSpec, Vec<String>), CliError> {
    let help = spec::command_by_words(&["help"]).expect("the table has help");
    let version = spec::command_by_words(&["version"]).expect("the table has version");
    let Some(first) = words.first().cloned() else {
        return Err(CliError::cli(
            CliErrorCode::UsageError,
            "no command was given; run RBCSP.exe help for the list of commands",
        ));
    };
    let rest = words[1..].to_vec();
    let (command, rest) = match first.as_str() {
        "-h" | "--help" => (help, rest),
        "--version" => (version, rest),
        option if option.starts_with('-') => {
            return Err(CliError::cli(
                CliErrorCode::UsageError,
                format!(
                    "{option} is an option, and a command comes first: RBCSP.exe <command> [options]"
                ),
            )
            .with_detail(detail_argument(option)));
        }
        word => {
            if let Some(command) = spec::command_by_words(&[word]) {
                (command, rest)
            } else if !spec::commands_of_noun(word).is_empty() {
                resolve_noun(word, rest)?
            } else {
                return Err(unknown_command(word, &command_candidates(word)));
            }
        }
    };
    if command.id == CommandId::Help {
        // `help -h` and `help instance --help` ask for what help already
        // prints.
        let topic = rest
            .into_iter()
            .filter(|word| word != "-h" && word != "--help")
            .collect();
        return Ok((help, topic));
    }
    if asks_for_help(&rest) {
        return Ok((
            help,
            command
                .words
                .iter()
                .map(|word| (*word).to_owned())
                .collect(),
        ));
    }
    Ok((command, rest))
}

fn resolve_noun(
    noun: &str,
    mut rest: Vec<String>,
) -> Result<(&'static CommandSpec, Vec<String>), CliError> {
    let verbs = spec::commands_of_noun(noun);
    let paths: Vec<String> = verbs.iter().map(|command| command.path()).collect();
    let Some(verb) = rest.first().cloned() else {
        return Err(CliError::cli(
            CliErrorCode::UsageError,
            format!(
                "{noun} needs a subcommand: {}",
                verbs
                    .iter()
                    .map(|command| command.words[1])
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
        .with_detail(detail_candidates(&paths)));
    };
    if verb == "-h" || verb == "--help" {
        let help = spec::command_by_words(&["help"]).expect("the table has help");
        return Ok((help, vec![noun.to_owned()]));
    }
    if let Some(command) = verbs.iter().find(|command| command.words[1] == verb) {
        rest.remove(0);
        return Ok((command, rest));
    }
    let candidates = candidates(&verb, verbs.iter().map(|command| command.words[1]))
        .into_iter()
        .map(|candidate| format!("{noun} {candidate}"))
        .collect::<Vec<_>>();
    Err(unknown_command(
        &format!("{noun} {verb}"),
        if candidates.is_empty() {
            &paths
        } else {
            &candidates
        },
    ))
}

fn asks_for_help(rest: &[String]) -> bool {
    rest.iter()
        .take_while(|word| word.as_str() != "--")
        .any(|word| word == "-h" || word == "--help")
}

/// Every command path whose first word is close to `typed`.
pub(crate) fn command_candidates(typed: &str) -> Vec<String> {
    candidates(typed, spec::first_words().into_iter())
        .into_iter()
        .flat_map(|word| {
            let nouns = spec::commands_of_noun(word);
            if nouns.is_empty() {
                vec![word.to_owned()]
            } else {
                nouns.iter().map(|command| command.path()).collect()
            }
        })
        .collect()
}

pub(crate) fn unknown_command(typed: &str, candidates: &[String]) -> CliError {
    let mut message = format!("{typed} is not a command");
    if let Some(first) = candidates.first() {
        message.push_str(&format!("; did you mean {first}?"));
    }
    CliError::cli(CliErrorCode::UnknownCommand, message).with_detail(detail_candidates(candidates))
}

/// Parses what follows the command words against the command's table entry.
pub(crate) fn parse(spec: &'static CommandSpec, rest: Vec<String>) -> Result<ParsedArgs, CliError> {
    let mut positionals = Vec::new();
    let mut given: Vec<(&'static OptionSpec, Value)> = Vec::new();
    let mut words = rest.into_iter().peekable();
    let mut options_ended = false;
    while let Some(word) = words.next() {
        if options_ended || !word.starts_with("--") || word == "--" {
            if word == "--" && !options_ended {
                options_ended = true;
                continue;
            }
            if word.starts_with('-') && word.len() > 1 && !options_ended {
                return Err(usage(
                    &word,
                    format!("{word} is not an option of {}", spec.path()),
                ));
            }
            positionals.push(word);
            continue;
        }
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (word.clone(), None),
        };
        let Some(option) = spec.option(&name) else {
            return Err(unknown_option(spec, &name));
        };
        let value = if option.kind == ValueKind::Flag {
            if inline.is_some() {
                return Err(usage(
                    option.name,
                    format!("{} takes no value", option.name),
                ));
            }
            Value::Flag
        } else {
            let text = match inline {
                Some(text) => text,
                None => match words.next() {
                    Some(next) if !next.starts_with("--") => next,
                    _ => {
                        return Err(usage(
                            option.name,
                            format!(
                                "{} needs a value: {} {}",
                                option.name,
                                option.name,
                                option.value_name.unwrap_or("VALUE")
                            ),
                        ));
                    }
                },
            };
            parse_value(option, &text).map_err(|reason| {
                usage(
                    option.name,
                    format!("{} {text:?} is not accepted: {reason}", option.name),
                )
            })?
        };
        if !option.repeatable && given.iter().any(|(seen, _)| seen.name == option.name) {
            return Err(usage(
                option.name,
                format!("{} may be given only once", option.name),
            ));
        }
        given.push((option, value));
        if option.name == "--section" {
            while let Some(text) = words.next_if(|word| !word.starts_with('-')) {
                let key = parse_value(option, &text).map_err(|e| usage(option.name, e))?;
                given.push((option, key));
            }
        }
    }
    let positional_values = check_positionals(spec, &positionals)?;
    for option in spec.options.iter().filter(|option| option.required) {
        if !given.iter().any(|(seen, _)| seen.name == option.name) {
            return Err(usage(
                option.name,
                format!("{} needs {}", spec.path(), option.name),
            ));
        }
    }
    let has = |name: &str| given.iter().any(|(o, _)| o.name == name);
    if spec.id == CommandId::ServiceStatus && has("--campus") && !has("--term") {
        return Err(usage("--campus", "--campus requires --term"));
    }
    if spec.id == CommandId::WatchAck {
        let valid = if has("--all") {
            positionals.is_empty() && !has("--episode") && !has("--watch-id")
        } else {
            positionals.len() == 1 && has("--episode")
        };
        if !valid {
            return Err(usage(
                "--all",
                "Use --all alone or give KEY and --episode UUID.",
            ));
        }
    }
    Ok(ParsedArgs {
        spec,
        positionals,
        positional_values,
        given,
    })
}

/// Checks the count of the positional arguments and reads each by the kind
/// of its table entry. Words past the last entry belong to it, which the
/// table allows only when that entry is repeatable.
fn check_positionals(
    spec: &'static CommandSpec,
    positionals: &[String],
) -> Result<Vec<Value>, CliError> {
    let takes_many = spec
        .positionals
        .last()
        .is_some_and(|positional| positional.repeatable);
    if !takes_many && positionals.len() > spec.positionals.len() {
        let extra = &positionals[spec.positionals.len()];
        return Err(usage(
            extra,
            format!("{} takes no argument {extra:?}", spec.path()),
        ));
    }
    let required = spec
        .positionals
        .iter()
        .filter(|positional| positional.required)
        .count();
    if positionals.len() < required {
        let missing = &spec.positionals[positionals.len()];
        return Err(usage(
            missing.name,
            format!("{} needs {}", spec.path(), missing.name),
        ));
    }
    positionals
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let Some(positional) = spec.positionals.get(index).or(spec.positionals.last()) else {
                return Err(usage(
                    text,
                    format!("{} takes no argument {text:?}", spec.path()),
                ));
            };
            parse_kind(positional.kind, text).map_err(|reason| {
                usage(
                    positional.name,
                    format!("{} {text:?} is not accepted: {reason}", positional.name),
                )
            })
        })
        .collect()
}

/// A usage error about `argument`: the command line cannot be right, and
/// nothing is sent.
pub(crate) fn usage(argument: &str, message: impl Into<String>) -> CliError {
    CliError::cli(CliErrorCode::UsageError, message).with_detail(detail_argument(argument))
}

fn unknown_option(spec: &CommandSpec, name: &str) -> CliError {
    let accepted: Vec<&'static str> = spec.accepted_options().map(|option| option.name).collect();
    let candidates: Vec<String> = candidates(name, accepted.iter().copied())
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut message = format!("{name} is not an option of {}", spec.path());
    if let Some(first) = candidates.first() {
        message.push_str(&format!("; did you mean {first}?"));
    }
    CliError::cli(CliErrorCode::UsageError, message)
        .with_detail(detail_argument(name))
        .with_detail(detail_candidates(&candidates))
}

/// Parses `text` as a value of `option`, including its range.
pub(crate) fn parse_value(option: &OptionSpec, text: &str) -> Result<Value, String> {
    let value = parse_kind(option.kind, text)?;
    check_range(option, &value)?;
    Ok(value)
}

/// Parses `text` as a value of `kind`. An enumerated value is matched by its
/// name or any alias, ignoring case, and read as its name.
fn parse_kind(kind: ValueKind, text: &str) -> Result<Value, String> {
    Ok(match kind {
        ValueKind::Flag => return Err("a flag takes no value".to_owned()),
        ValueKind::Duration => Value::Duration(parse_duration(text)?),
        ValueKind::Integer => Value::Integer(parse_integer(text)?),
        ValueKind::Enum(values) => Value::Enum(enum_value(values, text)?),
        ValueKind::EnumList(values) => {
            let mut chosen: Vec<&'static str> = Vec::new();
            for part in text.split(',') {
                let name = enum_value(values, part.trim())?;
                if !chosen.contains(&name) {
                    chosen.push(name);
                }
            }
            Value::EnumList(chosen)
        }
        ValueKind::CommandWords => {
            if text.is_empty() {
                return Err("expected text".to_owned());
            }
            Value::Text(text.to_owned())
        }
        ValueKind::Text => {
            if text.trim().is_empty() {
                return Err("expected text".to_owned());
            }
            if text.chars().any(char::is_control) {
                return Err("the text holds a control character".to_owned());
            }
            Value::Text(text.to_owned())
        }
        ValueKind::Uuid => Value::Uuid(text.parse().map_err(|_| "expected a UUID".to_owned())?),
        ValueKind::DurationOrUnlimited if text.eq_ignore_ascii_case("unlimited") => {
            Value::Enum("unlimited")
        }
        ValueKind::DurationOrUnlimited => {
            let duration = parse_duration(text)?;
            if duration.is_zero() {
                return Err("expected a positive duration or unlimited".into());
            }
            Value::Duration(duration)
        }
        ValueKind::Term => Value::Term(input::term(text)?),
        ValueKind::Campus => Value::Campus(input::campus(text)?),
        ValueKind::SectionKey => Value::SectionKey(input::section_key(text)?),
        ValueKind::CourseKey => Value::CourseKey(input::course_key(text)?),
        ValueKind::CreditRange => Value::Credits(input::credits(text)?),
        ValueKind::Window => Value::Window(input::window(text)?),
    })
}

/// The table spelling of the value `text` names, by name or alias,
/// ignoring case.
fn enum_value(values: &'static [EnumValue], text: &str) -> Result<&'static str, String> {
    values
        .iter()
        .find(|value| value.matches(text))
        .map(|value| value.name)
        .ok_or_else(|| {
            format!(
                "expected one of {}",
                values
                    .iter()
                    .map(|value| value.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

fn check_range(option: &OptionSpec, value: &Value) -> Result<(), String> {
    let bound = |text: &'static str| match option.kind {
        ValueKind::Duration => parse_duration(text).map(Value::Duration),
        ValueKind::Integer => parse_integer(text).map(Value::Integer),
        _ => Err(format!("{} has no ordered values", option.name)),
    };
    let outside = |value: &Value, bound: &Value, below: bool| match (value, bound) {
        (Value::Duration(value), Value::Duration(bound)) => {
            if below {
                value < bound
            } else {
                value > bound
            }
        }
        (Value::Integer(value), Value::Integer(bound)) => {
            if below {
                value < bound
            } else {
                value > bound
            }
        }
        _ => false,
    };
    if let Some(min) = option.min
        && outside(value, &bound(min)?, true)
    {
        return Err(format!("the smallest value is {min}"));
    }
    if let Some(max) = option.max
        && outside(value, &bound(max)?, false)
    {
        return Err(format!("the largest value is {max}"));
    }
    Ok(())
}

/// A whole number and one unit: `90s`, `10m`, `2h`. The unit is required, so
/// a bare number cannot be read as seconds by one caller and minutes by
/// another.
pub(crate) fn parse_duration(text: &str) -> Result<Duration, String> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);
    if number.is_empty() || number.len() > 9 {
        return Err("write a whole number and a unit, such as 90s, 10m or 2h".to_owned());
    }
    let seconds_per_unit = match unit.to_ascii_lowercase().as_str() {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        _ => return Err("the unit must be s, m or h, such as 90s, 10m or 2h".to_owned()),
    };
    let number: u64 = number
        .parse()
        .map_err(|_| "the number is too large".to_owned())?;
    Ok(Duration::from_secs(number * seconds_per_unit))
}

fn parse_integer(text: &str) -> Result<u64, String> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) || text.len() > 19 {
        return Err("write a whole number".to_owned());
    }
    text.parse()
        .map_err(|_| "the number is too large".to_owned())
}

/// The known names closest to `typed`: within an edit distance of a third of
/// its length (at least one), or starting with it, nearest first, at most
/// three.
pub(crate) fn candidates<'a>(typed: &str, known: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let typed_lower = typed.to_ascii_lowercase();
    let limit = (typed.chars().count() / 3).max(1);
    let mut scored: Vec<(usize, &'a str)> = known
        .filter_map(|candidate| {
            let distance = edit_distance(&typed_lower, &candidate.to_ascii_lowercase());
            let prefix = typed_lower.len() >= 2 && candidate.starts_with(typed_lower.as_str());
            (distance <= limit || prefix).then_some((distance, candidate))
        })
        .collect();
    scored.sort();
    scored.dedup_by(|left, right| left.1 == right.1);
    scored
        .into_iter()
        .take(3)
        .map(|(_, candidate)| candidate)
        .collect()
}

/// The optimal string alignment distance: insertions, deletions,
/// substitutions and swaps of two neighbouring characters each cost one, so
/// `strat` is one edit from `start`, as a typing slip is.
fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let width = right.len() + 1;
    let mut table = vec![0_usize; (left.len() + 1) * width];
    for row in 0..=left.len() {
        table[row * width] = row;
    }
    for (column, cell) in table.iter_mut().take(width).enumerate() {
        *cell = column;
    }
    for row in 1..=left.len() {
        for column in 1..=right.len() {
            let cost = usize::from(left[row - 1] != right[column - 1]);
            let mut best = (table[(row - 1) * width + column] + 1)
                .min(table[row * width + column - 1] + 1)
                .min(table[(row - 1) * width + column - 1] + cost);
            if row > 1
                && column > 1
                && left[row - 1] == right[column - 2]
                && left[row - 2] == right[column - 1]
            {
                best = best.min(table[(row - 2) * width + column - 2] + 1);
            }
            table[row * width + column] = best;
        }
    }
    table[left.len() * width + right.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::output::ExitStatus;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn parsed(line: &str) -> ParsedArgs {
        let (command, rest) =
            resolve(words(line)).unwrap_or_else(|error| panic!("{line}: {error:?}"));
        parse(command, rest).unwrap_or_else(|error| panic!("{line}: {error:?}"))
    }

    fn refused(line: &str) -> CliError {
        match resolve(words(line)).and_then(|(command, rest)| parse(command, rest)) {
            Ok(parsed) => panic!("{line} was accepted as {}", parsed.spec().path()),
            Err(error) => error,
        }
    }

    #[test]
    fn every_command_of_this_phase_accepts_its_ordinary_forms() {
        let cases: &[(&str, CommandId)] = &[
            ("help", CommandId::Help),
            ("help instance start", CommandId::Help),
            ("-h", CommandId::Help),
            ("--help instance", CommandId::Help),
            ("describe", CommandId::Describe),
            ("describe --pretty --utf8", CommandId::Describe),
            ("version", CommandId::Version),
            ("--version", CommandId::Version),
            ("version --verbose", CommandId::Version),
            ("instance status", CommandId::InstanceStatus),
            (
                "instance status --timeout 5s --max-bytes 2048",
                CommandId::InstanceStatus,
            ),
            ("instance start", CommandId::InstanceStart),
            (
                "instance start --idle-exit 30m --start-timeout 90s --timeout 2m",
                CommandId::InstanceStart,
            ),
            ("instance stop", CommandId::InstanceStop),
            ("instance stop --force --wait 30s", CommandId::InstanceStop),
            ("serve --headless", CommandId::Serve),
            ("serve --headless --idle-exit 2h", CommandId::Serve),
        ];
        for (line, expected) in cases {
            assert_eq!(parsed(line).spec().id, *expected, "{line}");
        }
    }

    #[test]
    fn every_query_command_accepts_its_ordinary_forms() {
        let cases: &[(&str, CommandId)] = &[
            ("service status", CommandId::ServiceStatus),
            (
                "service status --view full --no-start",
                CommandId::ServiceStatus,
            ),
            (
                "catalog subjects --term current --campus nb --query computer --limit 5",
                CommandId::CatalogSubjects,
            ),
            (
                "catalog subjects --term=fall-2026",
                CommandId::CatalogSubjects,
            ),
            (
                "catalog core-codes --term next --campus NB --campus cm",
                CommandId::CatalogCoreCodes,
            ),
            (
                "filters options keyword --term 92026 --campus NB --query calc",
                CommandId::FiltersOptions,
            ),
            (
                "filters options COURSE_NUMBER_BAND --term 92026 --campus nk --limit 100",
                CommandId::FiltersOptions,
            ),
            (
                "courses search --term current --keyword calculus --wait-ready 0s",
                CommandId::CoursesSearch,
            ),
            (
                "courses search --term 92026 --credits 3.. --sort title --page 3 \
                 --sections-per-course 0",
                CommandId::CoursesSearch,
            ),
            ("courses show 92026/NB/01:198:111", CommandId::CoursesShow),
            (
                "courses show next/cm/50:198:111 --view=full",
                CommandId::CoursesShow,
            ),
            (
                "sections search --term 92026 --available TUE@12:00-18:00 --sort open:asc \
                 --include-incomplete prerequisite,modality",
                CommandId::SectionsSearch,
            ),
            ("sections show 92026/NB/09223", CommandId::SectionsShow),
            ("open status 92026/NB/09223", CommandId::OpenStatus),
            (
                "open status current/NB/09223 next/nk/00001 --max-bytes 2048",
                CommandId::OpenStatus,
            ),
        ];
        for (line, expected) in cases {
            assert_eq!(parsed(line).spec().id, *expected, "{line}");
        }
    }

    #[test]
    fn query_values_are_read_into_their_contract_forms() {
        let args = parsed(
            "courses search --term fall-2026 --campus nb --campus Cm --modality IN-PERSON \
             --modality ON_CAMPUS_OR_IN_PERSON --sort COURSE_IDENTIFIER --credits ..3.5 \
             --include-incomplete modality --include-incomplete prerequisite,modality",
        );
        assert_eq!(
            args.term("--term"),
            TermArg::Id(bcsp_contracts::TermId::try_from("92026").unwrap())
        );
        assert_eq!(
            args.campuses("--campus")
                .iter()
                .map(|campus| campus.as_str())
                .collect::<Vec<_>>(),
            ["NB", "CM"]
        );
        // One value given in two spellings is chosen once.
        assert_eq!(args.choices("--modality"), ["in-person"]);
        assert_eq!(args.choice("--sort"), "course:asc");
        assert_eq!(
            args.choices("--include-incomplete"),
            ["modality", "prerequisite"]
        );
        let credits = args.credits("--credits").unwrap();
        assert_eq!(
            (credits.minimum_hundredths(), credits.maximum_hundredths()),
            (None, Some(350))
        );
        // Defaults come from the table.
        assert_eq!(args.choice("--prerequisite"), "any");
        assert_eq!(args.integer("--page-size"), 10);
        assert_eq!(args.integer("--sections-per-course"), 5);
        assert_eq!(args.choice("--view"), "summary");
        assert_eq!(args.text("--subject"), None);

        let sections = parsed("sections search --term next");
        assert_eq!(sections.term("--term"), TermArg::Next);
        assert_eq!(sections.choice("--sort"), "index:asc");
        assert_eq!(sections.integer("--page-size"), 20);
        // Without a direction, the short spelling and the instance's name of
        // a sort field sort the same way.
        for (typed, read) in [
            ("open", "open:desc"),
            ("OPEN_STATUS", "open:desc"),
            ("open_status", "open:desc"),
            ("OPEN_STATUS:ASCENDING", "open:asc"),
            ("index", "index:asc"),
            ("SECTION_INDEX", "index:asc"),
            ("number", "number:asc"),
            ("SECTION_NUMBER", "number:asc"),
            ("course", "course:asc"),
            ("COURSE_IDENTIFIER", "course:asc"),
        ] {
            assert_eq!(
                parsed(&format!("sections search --term 92026 --sort {typed}")).choice("--sort"),
                read,
                "{typed}"
            );
        }
        for (typed, read) in [
            ("relevance", "relevance:desc"),
            ("RELEVANCE", "relevance:desc"),
            ("course", "course:asc"),
            ("COURSE_IDENTIFIER", "course:asc"),
            ("title", "title:asc"),
            ("TITLE", "title:asc"),
        ] {
            assert_eq!(
                parsed(&format!("courses search --term 92026 --sort {typed}")).choice("--sort"),
                read,
                "{typed}"
            );
        }

        let open = parsed("open status CURRENT/nb/09223 92026/NB/00001");
        let keys: Vec<String> = open
            .positional_values()
            .iter()
            .map(|value| match value {
                Value::SectionKey(key) => format!("{}/{}/{}", key.term, key.campus, key.index),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(keys, ["current/NB/09223", "92026/NB/00001"]);
        match &parsed("courses show 92026/nb/01:198:111").positional_values()[0] {
            Value::CourseKey(key) => {
                assert_eq!(key.campus.as_str(), "NB");
                assert_eq!(key.course.as_str(), "01:198:111");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parsed("filters options Meeting-Location --term 92026 --campus NB").positional_values(),
            [Value::Enum("meeting-location")]
        );
    }

    #[test]
    fn query_values_that_cannot_be_right_are_refused_before_anything_runs() {
        for (line, argument) in [
            ("courses search", "--term"),
            ("courses search --term 9202", "--term"),
            ("courses search --term fall2026", "--term"),
            // TERM takes three forms only; another term ID the contract
            // allows is not one of them.
            ("courses search --term FALL2026", "--term"),
            ("courses search --term SPRING_2027", "--term"),
            ("courses search --term AUTUMN-2026", "--term"),
            ("catalog subjects --term T2026F", "--term"),
            ("open status T2026F/NB/09223", "KEY"),
            ("courses search --term 92026 --campus N-B", "--campus"),
            ("courses search --term 92026 --credits 4..3", "--credits"),
            ("courses search --term 92026 --credits 3", "--credits"),
            (
                "courses search --term 92026 --available TUE@18:00-12:00",
                "--available",
            ),
            (
                "courses search --term 92026 --available TUE12:00-18:00",
                "--available",
            ),
            ("courses search --term 92026 --page-size 0", "--page-size"),
            ("courses search --term 92026 --page-size 201", "--page-size"),
            ("courses search --term 92026 --page 0", "--page"),
            ("courses search --term 92026 --sort fastest", "--sort"),
            (
                "courses search --term 92026 --location-mode all",
                "--location-mode",
            ),
            ("sections search --term 92026 --sort relevance", "--sort"),
            (
                "sections search --term 92026 --sections-per-course 3",
                "--sections-per-course",
            ),
            (
                "sections search --term 92026 --include-incomplete modality,credits",
                "--include-incomplete",
            ),
            ("courses show 92026/NB", "KEY"),
            (
                "courses show 92026/NB/01:198:111 92026/NB/01:198:112",
                "92026/NB/01:198:112",
            ),
            ("sections show 92026/NB/922", "KEY"),
            ("open status", "KEY"),
            ("open status 92026/NB/09223 9202/NB/09224", "KEY"),
            ("filters options grades --term 92026 --campus NB", "FIELD"),
            ("filters options keyword --term 92026", "--campus"),
            (
                "filters options keyword --term 92026 --campus NB --limit 101",
                "--limit",
            ),
            ("catalog subjects --term 92026 --limit 0", "--limit"),
            ("catalog subjects --term 92026 --view full", "--view"),
            ("service status --campus NB", "--campus"),
        ] {
            let error = refused(line);
            assert_eq!(error.code_name(), "USAGE_ERROR", "{line}");
            assert_eq!(error.exit(), ExitStatus::Usage, "{line}");
            assert!(
                error
                    .details()
                    .iter()
                    .any(|detail| detail["kind"] == "ARGUMENT" && detail["name"] == argument),
                "{line}: {:?}",
                error.details()
            );
        }
        // A misspelt verb of a new noun comes with the nearest one.
        let error = refused("courses serch --term 92026");
        assert_eq!(error.code_name(), "UNKNOWN_COMMAND");
        assert_eq!(
            error
                .details()
                .iter()
                .find(|detail| detail["kind"] == "CANDIDATES")
                .expect("candidates")["values"][0],
            "courses search"
        );
    }

    #[test]
    fn every_example_default_and_bound_in_the_table_is_accepted_by_the_parser() {
        let mut paths = std::collections::BTreeSet::new();
        for command in spec::commands() {
            assert!(
                paths.insert(command.path()),
                "{} is listed twice",
                command.path()
            );
            assert!(!command.examples.is_empty(), "{}", command.path());
            for example in command.examples {
                let line = example
                    .strip_prefix("RBCSP.exe ")
                    .unwrap_or_else(|| panic!("{example} starts with RBCSP.exe"));
                let parsed = parsed(line);
                // `instance stop --help` is an example of help.
                if parsed.spec().id != CommandId::Help {
                    assert_eq!(parsed.spec().path(), command.path(), "{example}");
                }
            }
            let mut names = std::collections::BTreeSet::new();
            for option in command.accepted_options() {
                assert!(
                    names.insert(option.name),
                    "{}: {} is accepted twice",
                    command.path(),
                    option.name
                );
                for text in [option.default, option.min, option.max]
                    .into_iter()
                    .flatten()
                {
                    assert!(
                        parse_value(option, text).is_ok(),
                        "{}: {} {text}",
                        command.path(),
                        option.name
                    );
                }
            }
            for name in command.global_options {
                assert!(
                    spec::global_option(name).is_some(),
                    "{}: {name}",
                    command.path()
                );
                assert!(
                    command.options.iter().all(|option| option.name != *name),
                    "{}: {name} is both its own option and a global one",
                    command.path()
                );
            }
        }
        for option in spec::GLOBAL_OPTIONS {
            for text in [option.default, option.min, option.max]
                .into_iter()
                .flatten()
            {
                assert!(parse_value(option, text).is_ok(), "{} {text}", option.name);
            }
            assert_enumeration_is_unambiguous(option.name, option.kind);
        }
        for command in spec::commands() {
            for option in command.options {
                assert_enumeration_is_unambiguous(option.name, option.kind);
            }
            for (index, positional) in command.positionals.iter().enumerate() {
                assert_ne!(
                    positional.kind,
                    ValueKind::Flag,
                    "{}: a positional argument has a value",
                    command.path()
                );
                assert!(
                    !positional.repeatable || index + 1 == command.positionals.len(),
                    "{}: only the last positional argument may repeat",
                    command.path()
                );
                assert_enumeration_is_unambiguous(positional.name, positional.kind);
            }
        }
        assert_enumeration_is_unambiguous("CHOOSING", MODES_KIND);
    }

    /// No spelling of an enumeration, name or alias, means two values.
    fn assert_enumeration_is_unambiguous(name: &str, kind: ValueKind) {
        let Some(values) = kind.values() else {
            return;
        };
        let mut seen = std::collections::BTreeSet::new();
        for value in values {
            for spelling in std::iter::once(value.name).chain(value.aliases.iter().copied()) {
                assert!(
                    seen.insert(spelling.to_ascii_lowercase()),
                    "{name}: {spelling} is spelled twice"
                );
            }
        }
    }

    const MODES_KIND: ValueKind = ValueKind::Enum(&[
        spec::EnumValue {
            name: "in-person",
            aliases: &["IN_PERSON"],
        },
        spec::EnumValue::plain("online"),
    ]);

    /// A command as the next step adds them, with an enumerated positional
    /// argument whose values have wire names, and a repeatable option.
    static CHOOSING: CommandSpec = CommandSpec {
        id: CommandId::Version,
        words: &["test", "choose"],
        phase: "P1",
        summary: "",
        description: &[],
        positionals: &[spec::PositionalSpec {
            name: "MODE",
            kind: MODES_KIND,
            required: true,
            repeatable: false,
            description: "",
        }],
        options: &[OptionSpec {
            name: "--also",
            value_name: Some("MODE"),
            kind: MODES_KIND,
            required: false,
            repeatable: true,
            default: None,
            min: None,
            max: None,
            filter_field: None,
            description: "",
        }],
        global_options: &[],
        output_format: spec::OutputFormat::Json,
        output: "",
        maps_to: &[],
        examples: &[],
        error_codes: &[],
    };

    #[test]
    fn positional_arguments_are_read_by_their_kind() {
        for (typed, read) in [
            ("in-person", "in-person"),
            ("IN_PERSON", "in-person"),
            ("in_person", "in-person"),
            ("ONLINE", "online"),
        ] {
            let args =
                parse(&CHOOSING, words(typed)).unwrap_or_else(|error| panic!("{typed}: {error:?}"));
            assert_eq!(args.positionals(), [typed.to_owned()], "as typed");
            assert_eq!(args.positional_values(), [Value::Enum(read)], "{typed}");
        }
        // Refused before anything is sent, naming the argument.
        for typed in [&["hybrid"][..], &[""][..]] {
            let error = parse(
                &CHOOSING,
                typed.iter().map(|word| (*word).to_owned()).collect(),
            )
            .expect_err("not a mode");
            assert_eq!(error.code_name(), "USAGE_ERROR", "{typed:?}");
            assert_eq!(error.exit(), ExitStatus::Usage);
            assert!(
                error
                    .details()
                    .iter()
                    .any(|detail| detail["kind"] == "ARGUMENT" && detail["name"] == "MODE"),
                "{:?}",
                error.details()
            );
        }
        // The words of help's COMMAND are text, every one of them.
        let help = parsed("help instance start");
        assert_eq!(
            help.positional_values(),
            [
                Value::Text("instance".to_owned()),
                Value::Text("start".to_owned())
            ]
        );
    }

    #[test]
    fn a_repeatable_option_keeps_every_value_in_order() {
        let args = parse(
            &CHOOSING,
            words("online --also IN_PERSON --also=online --also In-Person"),
        )
        .unwrap();
        assert_eq!(
            args.values("--also"),
            [
                &Value::Enum("in-person"),
                &Value::Enum("online"),
                &Value::Enum("in-person")
            ]
        );
        assert!(args.values("--pretty").is_empty());
        let error = parse(&CHOOSING, words("online --also remote")).expect_err("not a mode");
        assert_eq!(error.code_name(), "USAGE_ERROR");
    }

    /// A query command as the next step adds them: it accepts the global
    /// options no command of this step takes.
    static QUERYING: CommandSpec = CommandSpec {
        id: CommandId::Version,
        words: &["test", "query"],
        phase: "P1",
        summary: "",
        description: &[],
        positionals: &[],
        options: &[],
        global_options: &[
            "--timeout",
            "--no-start",
            "--start-timeout",
            "--wait-ready",
            "--view",
            "--max-bytes",
            "--pretty",
            "--utf8",
            "--verbose",
        ],
        output_format: spec::OutputFormat::Json,
        output: "",
        maps_to: &[],
        examples: &[],
        error_codes: &[],
    };

    #[test]
    fn the_global_options_of_the_query_commands_parse_with_their_defaults() {
        let args = parse(&QUERYING, Vec::new()).unwrap();
        assert_eq!(args.choice("--view"), "summary");
        assert!(!args.flag("--no-start"));
        assert_eq!(args.duration("--wait-ready"), Duration::from_secs(30));
        assert_eq!(args.duration("--start-timeout"), Duration::from_secs(60));

        let args = parse(
            &QUERYING,
            words("--view FULL --no-start --wait-ready=0s --max-bytes 4096"),
        )
        .unwrap();
        assert_eq!(args.choice("--view"), "full");
        assert!(args.flag("--no-start"));
        assert_eq!(args.duration("--wait-ready"), Duration::ZERO);
        assert_eq!(args.integer("--max-bytes"), 4_096);

        let error = parse(&QUERYING, words("--view detailed")).expect_err("not a view");
        assert_eq!(error.code_name(), "USAGE_ERROR");
    }

    #[test]
    fn a_value_may_follow_the_option_or_its_equals_sign() {
        let spaced = parsed("instance start --idle-exit 30m --start-timeout 90s");
        let joined = parsed("instance start --idle-exit=30m --start-timeout=90s");
        for args in [spaced, joined] {
            assert_eq!(args.duration("--idle-exit"), Duration::from_secs(1_800));
            assert_eq!(args.duration("--start-timeout"), Duration::from_secs(90));
            // Not given: the default from the table.
            assert_eq!(args.duration("--timeout"), Duration::from_secs(100));
        }
    }

    #[test]
    fn defaults_come_from_the_table() {
        let args = parsed("instance stop");
        assert!(!args.flag("--force"));
        assert_eq!(args.duration("--wait"), Duration::from_secs(20));
        assert_eq!(args.integer("--max-bytes"), 65_536);
        let args = parsed("serve --headless");
        assert_eq!(args.duration("--idle-exit"), Duration::from_secs(600));
    }

    #[test]
    fn durations_need_a_whole_number_and_a_unit() {
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7_200)));
        assert_eq!(parse_duration("2H"), Ok(Duration::from_secs(7_200)));
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        for refused in [
            "",
            "90",
            "s",
            "1.5s",
            "-5s",
            "5 s",
            "5ms",
            "5d",
            "1m30s",
            "9999999999s",
        ] {
            assert!(parse_duration(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn values_outside_the_range_are_refused_before_anything_runs() {
        for line in [
            "instance start --idle-exit 4s",
            "instance start --idle-exit 25h",
            "serve --headless --idle-exit 0s",
            "instance status --max-bytes 1023",
            "instance status --max-bytes 67108865",
            "instance status --timeout 0s",
            "instance stop --wait 0s",
        ] {
            let error = refused(line);
            assert_eq!(error.code_name(), "USAGE_ERROR", "{line}");
            assert_eq!(error.exit(), ExitStatus::Usage, "{line}");
        }
        // The bounds themselves are accepted.
        parsed("instance start --idle-exit 5s");
        parsed("instance start --idle-exit 24h");
        parsed("instance status --max-bytes 1024");
    }

    #[test]
    fn options_are_checked_against_the_command_that_was_named() {
        for (line, argument) in [
            ("instance status --force", "--force"),
            ("instance status --idle-exit 5m", "--idle-exit"),
            ("describe --timeout 5s", "--timeout"),
            ("serve --headless --pretty", "--pretty"),
            ("serve", "--headless"),
            ("instance stop --force=yes", "--force"),
            ("instance stop --wait", "--wait"),
            ("instance stop --wait --force", "--wait"),
            ("instance stop --wait 5s --wait 6s", "--wait"),
            ("instance status extra", "extra"),
            ("version -x", "-x"),
        ] {
            let error = refused(line);
            assert_eq!(error.code_name(), "USAGE_ERROR", "{line}");
            assert!(
                error
                    .details()
                    .iter()
                    .any(|detail| detail["kind"] == "ARGUMENT" && detail["name"] == argument),
                "{line}: {:?}",
                error.details()
            );
        }
    }

    #[test]
    fn an_unknown_option_comes_with_the_nearest_ones() {
        let error = refused("instance start --idle-exitt 5m");
        assert_eq!(error.code_name(), "USAGE_ERROR");
        let candidates = error
            .details()
            .iter()
            .find(|detail| detail["kind"] == "CANDIDATES")
            .expect("candidates")["values"]
            .clone();
        assert_eq!(candidates[0], "--idle-exit");
    }

    #[test]
    fn an_unknown_command_comes_with_the_nearest_commands() {
        for (line, first) in [
            ("instanse status", "instance status"),
            ("instance strat", "instance start"),
            ("descibe", "describe"),
            ("verison", "version"),
        ] {
            let error = refused(line);
            assert_eq!(error.code_name(), "UNKNOWN_COMMAND", "{line}");
            assert_eq!(error.exit(), ExitStatus::Usage, "{line}");
            let candidates = &error
                .details()
                .iter()
                .find(|detail| detail["kind"] == "CANDIDATES")
                .expect("candidates")["values"];
            assert_eq!(candidates[0], first, "{line}: {candidates}");
        }
        // Nothing near: still exit 2, with no candidates to offer.
        let error = refused("zzzzzzzz");
        assert_eq!(error.code_name(), "UNKNOWN_COMMAND");
        assert_eq!(error.exit(), ExitStatus::Usage);
    }

    #[test]
    fn an_option_first_or_a_noun_alone_is_a_usage_error() {
        assert_eq!(refused("--pretty").code_name(), "USAGE_ERROR");
        let error = refused("instance");
        assert_eq!(error.code_name(), "USAGE_ERROR");
        assert!(error.details().iter().any(
            |detail| detail["kind"] == "CANDIDATES" && detail["values"][0] == "instance status"
        ));
        assert_eq!(
            resolve(Vec::new()).expect_err("no words").code_name(),
            "USAGE_ERROR"
        );
    }

    #[test]
    fn help_after_a_command_is_the_help_of_that_command() {
        for (line, topic) in [
            ("instance start --help", "instance start"),
            ("instance stop --force -h", "instance stop"),
            ("serve -h", "serve"),
            ("instance --help", "instance"),
            ("describe --help", "describe"),
            ("help -h", ""),
            ("help instance start --help", "instance start"),
            ("--help --help", ""),
        ] {
            let args = parsed(line);
            assert_eq!(args.spec().id, CommandId::Help, "{line}");
            assert_eq!(args.positionals().join(" "), topic, "{line}");
        }
        // After `--` the words are not options.
        let error = refused("instance status -- --help");
        assert_eq!(error.code_name(), "USAGE_ERROR");
    }

    #[test]
    fn enumerations_ignore_case_and_report_the_table_spelling() {
        let option = spec::global_option("--view").expect("--view");
        assert_eq!(parse_value(option, "FULL"), Ok(Value::Enum("full")));
        assert_eq!(parse_value(option, "Summary"), Ok(Value::Enum("summary")));
        assert!(parse_value(option, "detailed").is_err());
    }

    #[test]
    fn non_unicode_arguments_are_a_usage_error() {
        #[cfg(windows)]
        let invalid = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[0xd800])
        };
        #[cfg(not(windows))]
        let invalid = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![0xff])
        };
        let error = text_arguments(vec![OsString::from("version"), invalid]).expect_err("invalid");
        assert_eq!(error.code_name(), "USAGE_ERROR");
    }

    #[test]
    fn candidates_are_near_or_share_the_prefix() {
        let known = ["status", "start", "stop"];
        assert_eq!(
            candidates("stat", known.iter().copied()),
            ["start", "status"]
        );
        assert_eq!(candidates("stpo", known.iter().copied()), ["stop"]);
        assert!(candidates("xyz", known.iter().copied()).is_empty());
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("strat", "start"), 1);
        assert_eq!(edit_distance("same", "same"), 0);
    }
}
