//! The command table.
//!
//! One static description of every command. The parser reads it to accept or
//! refuse a command line, `help` renders it as text and `describe` as JSON, so
//! what a caller is told and what the parser accepts cannot drift apart.
//! Defaults, minimums and maximums are kept as the text a caller would type
//! and are parsed with the same rules as a typed value; a test parses every
//! one of them.

use bcsp_contracts::{ApiErrorCode, FilterFieldId};

use super::output::{CliErrorCode, ErrorCode};
use crate::LocalApiErrorCode;

/// Which command a parsed command line runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommandId {
    Help,
    Describe,
    Version,
    InstanceStatus,
    InstanceStart,
    InstanceStop,
    Serve,
    ServiceStatus,
    CatalogSubjects,
    CatalogCoreCodes,
    FiltersOptions,
    CoursesSearch,
    CoursesShow,
    SectionsSearch,
    SectionsShow,
    OpenStatus,
    WatchList,
    WatchAdd,
    WatchRemove,
    WatchWait,
    TermsPull,
    History,
    FiltersValidate,
    FiltersSchema,
    OpenTarget,
    WatchEvents,
    WatchAck,
    WatchDismiss,
    WatchResume,
    WatchResetAudible,
    SettingsGet,
}

/// How the value of an option or positional argument is read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ValueKind {
    /// Present or absent; it takes no value.
    Flag,
    /// A whole number followed by the unit `s`, `m` or `h`.
    Duration,
    /// A whole number of zero or more.
    Integer,
    /// One of a fixed set of values, each matched by its name or any of its
    /// aliases without regard to case, and read as its name.
    Enum(&'static [EnumValue]),
    /// One or more values of an enumeration separated by commas, each read
    /// as for [`Self::Enum`].
    EnumList(&'static [EnumValue]),
    /// The words of a command path, as `help` takes them.
    CommandWords,
    /// Text that is not empty and holds no control character. The contract
    /// type it becomes checks it further before anything is sent.
    Text,
    Uuid,
    DurationOrUnlimited,
    /// A term ID such as 92026, `current` or `next`, or a season and year
    /// such as `fall-2026`.
    Term,
    /// A campus code, read in upper case.
    Campus,
    /// `TERM/CAMPUS/INDEX`.
    SectionKey,
    /// `TERM/CAMPUS/COURSE`.
    CourseKey,
    /// `MIN..MAX` credits.
    CreditRange,
    /// `DAY@HH:MM-HH:MM`.
    Window,
}

/// One value of an enumerated option or argument.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EnumValue {
    /// The spelling help and describe list, and the one a command reads.
    pub(crate) name: &'static str,
    /// Other spellings accepted for the same value, such as the name an
    /// instance uses for it on the wire.
    pub(crate) aliases: &'static [&'static str],
}

impl EnumValue {
    /// A value with no other spelling.
    pub(crate) const fn plain(name: &'static str) -> Self {
        Self { name, aliases: &[] }
    }

    /// Whether `text` names this value.
    pub(crate) fn matches(self, text: &str) -> bool {
        self.name.eq_ignore_ascii_case(text)
            || self
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(text))
    }
}

impl ValueKind {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Duration => "duration",
            Self::Integer => "integer",
            Self::Enum(_) => "enum",
            Self::EnumList(_) => "enum-list",
            Self::CommandWords => "command",
            Self::Text => "text",
            Self::Term => "term",
            Self::Uuid => "uuid",
            Self::DurationOrUnlimited => "duration-or-unlimited",
            Self::Campus => "campus",
            Self::SectionKey => "section-key",
            Self::CourseKey => "course-key",
            Self::CreditRange => "credit-range",
            Self::Window => "window",
        }
    }

    /// The values of an enumeration or a list of them; `None` for any other
    /// kind.
    pub(crate) const fn values(self) -> Option<&'static [EnumValue]> {
        match self {
            Self::Enum(values) | Self::EnumList(values) => Some(values),
            _ => None,
        }
    }

    /// The names of an enumeration's values, in table order.
    pub(crate) fn value_names(self) -> Option<Vec<&'static str>> {
        self.values()
            .map(|values| values.iter().map(|value| value.name).collect())
    }
}

/// One `--name` option.
pub(crate) struct OptionSpec {
    pub(crate) name: &'static str,
    /// What the help text calls the value; `None` for a flag.
    pub(crate) value_name: Option<&'static str>,
    pub(crate) kind: ValueKind,
    pub(crate) required: bool,
    /// A repeatable option may be given several times and its values add up.
    pub(crate) repeatable: bool,
    pub(crate) default: Option<&'static str>,
    pub(crate) min: Option<&'static str>,
    pub(crate) max: Option<&'static str>,
    /// The stable ID of the server filter field the option sets, if any.
    pub(crate) filter_field: Option<FilterFieldId>,
    pub(crate) description: &'static str,
}

/// One argument given by position rather than by name.
pub(crate) struct PositionalSpec {
    pub(crate) name: &'static str,
    pub(crate) kind: ValueKind,
    pub(crate) required: bool,
    pub(crate) repeatable: bool,
    pub(crate) description: &'static str,
}

/// What a command writes to stdout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputFormat {
    /// One JSON document and a line feed.
    Json,
    JsonLines,
    /// Plain text; `help` only.
    Text,
    /// Nothing that is part of the interface; `serve` only.
    Console,
}

impl OutputFormat {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::JsonLines => "json-lines",
            Self::Text => "text",
            Self::Console => "console",
        }
    }
}

/// One command.
pub(crate) struct CommandSpec {
    pub(crate) id: CommandId,
    pub(crate) words: &'static [&'static str],
    /// The delivery phase of the approved plan the command belongs to.
    pub(crate) phase: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) description: &'static [&'static str],
    pub(crate) positionals: &'static [PositionalSpec],
    pub(crate) options: &'static [OptionSpec],
    /// Names from [`GLOBAL_OPTIONS`] this command accepts.
    pub(crate) global_options: &'static [&'static str],
    pub(crate) output_format: OutputFormat,
    pub(crate) output: &'static str,
    pub(crate) maps_to: &'static [&'static str],
    pub(crate) examples: &'static [&'static str],
    pub(crate) error_codes: &'static [ErrorCode],
}

impl std::fmt::Debug for CommandSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "CommandSpec({})", self.path())
    }
}

impl CommandSpec {
    pub(crate) fn constraints(&self) -> &'static [&'static str] {
        match self.id {
            CommandId::WatchAck => &[
                "Use --all alone or supply KEY and --episode UUID together. --watch-id applies only to the single-episode form.",
            ],
            CommandId::ServiceStatus => &[
                "Every --campus requires --term. Supplying only --term expands its offered or ready campuses.",
            ],
            _ => &[],
        }
    }

    /// The command as it is written, such as `instance start`.
    pub(crate) fn path(&self) -> String {
        self.words.join(" ")
    }

    /// The command's own option `name`, or the global option of that name
    /// when the command accepts it.
    pub(crate) fn option(&self, name: &str) -> Option<&'static OptionSpec> {
        self.options
            .iter()
            .find(|option| option.name == name)
            .or_else(|| {
                self.global_options
                    .contains(&name)
                    .then(|| global_option(name))
                    .flatten()
            })
    }

    /// Every option this command accepts: its own first, then the globals.
    pub(crate) fn accepted_options(&self) -> impl Iterator<Item = &'static OptionSpec> + '_ {
        self.options.iter().chain(
            self.global_options
                .iter()
                .filter_map(|name| global_option(name)),
        )
    }

    /// The usage line, such as `RBCSP.exe instance start [options]`.
    pub(crate) fn usage(&self) -> String {
        let mut usage = format!("RBCSP.exe {}", self.path());
        for positional in self.positionals {
            let mut name = positional.name.to_owned();
            if positional.repeatable {
                name.push_str("...");
            }
            if positional.required {
                usage.push_str(&format!(" <{name}>"));
            } else {
                usage.push_str(&format!(" [{name}]"));
            }
        }
        for option in self.options.iter().filter(|option| option.required) {
            usage.push(' ');
            usage.push_str(option.name);
            if let Some(value_name) = option.value_name {
                usage.push(' ');
                usage.push_str(value_name);
            }
        }
        if self.options.iter().any(|option| !option.required) || !self.global_options.is_empty() {
            usage.push_str(" [options]");
        }
        usage
    }
}

pub(crate) fn global_option(name: &str) -> Option<&'static OptionSpec> {
    GLOBAL_OPTIONS.iter().find(|option| option.name == name)
}

/// The commands, in the order help and describe list them.
pub(crate) fn commands() -> &'static [CommandSpec] {
    COMMANDS
}

/// The command whose words are exactly `words`.
pub(crate) fn command_by_words(words: &[&str]) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|command| command.words == words)
}

/// The first words of every command, each once, in table order.
pub(crate) fn first_words() -> Vec<&'static str> {
    let mut words: Vec<&'static str> = Vec::new();
    for command in COMMANDS {
        if !words.contains(&command.words[0]) {
            words.push(command.words[0]);
        }
    }
    words
}

/// The commands that start with the noun `noun` and take a second word.
pub(crate) fn commands_of_noun(noun: &str) -> Vec<&'static CommandSpec> {
    COMMANDS
        .iter()
        .filter(|command| command.words.len() > 1 && command.words[0] == noun)
        .collect()
}

/// The global options at least one command accepts, in table order.
pub(crate) fn accepted_global_options() -> impl Iterator<Item = &'static OptionSpec> {
    GLOBAL_OPTIONS.iter().filter(|option| {
        COMMANDS
            .iter()
            .any(|command| command.global_options.contains(&option.name))
    })
}

const OUTPUT_OPTIONS: &[&str] = &["--pretty", "--utf8", "--verbose"];
const INSTANCE_OPTIONS: &[&str] = &[
    "--timeout",
    "--max-bytes",
    "--pretty",
    "--utf8",
    "--verbose",
];
const INSTANCE_START_OPTIONS: &[&str] = &[
    "--start-timeout",
    "--timeout",
    "--max-bytes",
    "--pretty",
    "--utf8",
    "--verbose",
];
/// The global options of a query with a summary and a full view.
const QUERY_OPTIONS: &[&str] = &[
    "--view",
    "--timeout",
    "--no-start",
    "--start-timeout",
    "--wait-ready",
    "--max-bytes",
    "--pretty",
    "--utf8",
    "--verbose",
];
/// The global options of a query with one view.
const LIST_OPTIONS: &[&str] = &[
    "--timeout",
    "--no-start",
    "--start-timeout",
    "--wait-ready",
    "--max-bytes",
    "--pretty",
    "--utf8",
    "--verbose",
];

/// Options shared by many commands. A command accepts only the ones its
/// `global_options` names; help and describe list only those some command
/// accepts.
pub(crate) static GLOBAL_OPTIONS: &[OptionSpec] = &[
    OptionSpec {
        name: "--timeout",
        value_name: Some("DURATION"),
        kind: ValueKind::Duration,
        required: false,
        repeatable: false,
        default: Some("100s"),
        min: Some("1s"),
        max: Some("24h"),
        filter_field: None,
        description: "The longest the whole command may take, including starting an instance and \
                      waiting for it.",
    },
    OptionSpec {
        name: "--no-start",
        value_name: None,
        kind: ValueKind::Flag,
        required: false,
        repeatable: false,
        default: None,
        min: None,
        max: None,
        filter_field: None,
        description: "Fail with INSTANCE_NOT_RUNNING instead of starting an instance when none is \
                      running.",
    },
    OptionSpec {
        name: "--start-timeout",
        value_name: Some("DURATION"),
        kind: ValueKind::Duration,
        required: false,
        repeatable: false,
        default: Some("60s"),
        min: Some("1s"),
        max: Some("24h"),
        filter_field: None,
        description: "How long to wait for an instance this command starts to answer. --timeout \
                      still bounds the whole command.",
    },
    OptionSpec {
        name: "--wait-ready",
        value_name: Some("DURATION"),
        kind: ValueKind::Duration,
        required: false,
        repeatable: false,
        default: Some("30s"),
        min: Some("0s"),
        max: Some("24h"),
        filter_field: None,
        description: "How long to keep asking, every 2 seconds, while the instance is still \
                      listing the terms and campuses Rutgers offers or preparing the course data \
                      a command needs. A term the instance prepares only once it is pulled in the \
                      page is not waited for. --timeout still bounds the whole command.",
    },
    OptionSpec {
        name: "--view",
        value_name: Some("summary|full"),
        kind: ValueKind::Enum(&[EnumValue::plain("summary"), EnumValue::plain("full")]),
        required: false,
        repeatable: false,
        default: Some("summary"),
        min: None,
        max: None,
        filter_field: None,
        description: "summary keeps the fields a caller needs, every open-status time included; \
                      full prints the instance's data unchanged.",
    },
    OptionSpec {
        name: "--max-bytes",
        value_name: Some("N"),
        kind: ValueKind::Integer,
        required: false,
        repeatable: false,
        default: Some("65536"),
        min: Some("1024"),
        max: Some("67108864"),
        filter_field: None,
        description: "Maximum bytes including LF for each JSON Lines event and the final success or error envelope. Lists and timeout sections lose whole items and report truncated. An indivisible oversized result returns OUTPUT_TOO_LARGE.",
    },
    OptionSpec {
        name: "--pretty",
        value_name: None,
        kind: ValueKind::Flag,
        required: false,
        repeatable: false,
        default: None,
        min: None,
        max: None,
        filter_field: None,
        description: "Indent the JSON document.",
    },
    OptionSpec {
        name: "--utf8",
        value_name: None,
        kind: ValueKind::Flag,
        required: false,
        repeatable: false,
        default: None,
        min: None,
        max: None,
        filter_field: None,
        description: "Write characters outside ASCII as UTF-8 instead of \\uXXXX escapes.",
    },
    OptionSpec {
        name: "--verbose",
        value_name: None,
        kind: ValueKind::Flag,
        required: false,
        repeatable: false,
        default: None,
        min: None,
        max: None,
        filter_field: None,
        description: "Write progress notes to stderr. Their text is not part of the interface.",
    },
];

const IDLE_EXIT_MIN: &str = "5s";
const IDLE_EXIT_MAX: &str = "24h";

/// An option with no default, bound or filter, to be filled in.
const fn option(
    name: &'static str,
    value_name: Option<&'static str>,
    kind: ValueKind,
    description: &'static str,
) -> OptionSpec {
    OptionSpec {
        name,
        value_name,
        kind,
        required: false,
        repeatable: false,
        default: None,
        min: None,
        max: None,
        filter_field: None,
        description,
    }
}

const TERM_TEXT: &str = "The term: a term ID such as 92026, current or next as the instance's term \
                         window names them, or a season and year such as fall-2026. The instance \
                         prepares the course data of the current term and the next two terms by itself; \
                         an earlier term of its window can be requested with RBCSP.exe terms pull <TERM> \
                         (TERM_NOT_PULLED until then).";

const TERM_FILTER: OptionSpec = OptionSpec {
    required: true,
    filter_field: Some(FilterFieldId::CourseTerm),
    ..option("--term", Some("TERM"), ValueKind::Term, TERM_TEXT)
};

const TERM_OPTION: OptionSpec = OptionSpec {
    required: true,
    ..option("--term", Some("TERM"), ValueKind::Term, TERM_TEXT)
};

const CAMPUS_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::CourseCampus),
    ..option(
        "--campus",
        Some("CAMPUS"),
        ValueKind::Campus,
        "A campus to search: NB, NK or CM, in any case. Without --campus the instance searches \
         every campus it offers for the term.",
    )
};

const CAMPUS_LIST: OptionSpec = OptionSpec {
    repeatable: true,
    ..option(
        "--campus",
        Some("CAMPUS"),
        ValueKind::Campus,
        "A campus to list: NB, NK or CM, in any case. Without --campus every campus the instance \
         offers for the term is listed, and each must be ready.",
    )
};

const CAMPUS_REQUIRED: OptionSpec = OptionSpec {
    required: true,
    repeatable: true,
    ..option(
        "--campus",
        Some("CAMPUS"),
        ValueKind::Campus,
        "A campus whose values to list: NB, NK or CM, in any case. At least one.",
    )
};

const CATALOG_QUERY: OptionSpec = option(
    "--query",
    Some("TEXT"),
    ValueKind::Text,
    "Keep the entries whose code or name contains this text, ignoring case. This command \
     filters; the instance returns the whole dictionary.",
);

const CATALOG_LIMIT: OptionSpec = OptionSpec {
    default: Some("50"),
    min: Some("1"),
    max: Some("1000"),
    ..option(
        "--limit",
        Some("N"),
        ValueKind::Integer,
        "The most entries to return; moreAvailable says whether more match.",
    )
};

const SUBJECT_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::CourseSubject),
    ..option(
        "--subject",
        Some("CODE"),
        ValueKind::Text,
        "A subject code such as 198, as RBCSP.exe catalog subjects lists them.",
    )
};

const KEYWORD_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::CourseText),
    ..option(
        "--keyword",
        Some("WORD"),
        ValueKind::Text,
        "A keyword: a whole word from the keyword list of the term and campus, as RBCSP.exe \
         filters options keyword lists it, or a course code such as 01:198:111; the case of \
         the letters A to Z does not matter. The instance refuses any other word, a part of a \
         listed word included, with INVALID_FILTER_OPTION. A course must contain every keyword \
         given; a value with spaces is one keyword per word, and 32 keywords at most.",
    )
};

const NUMBER_BAND_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::CourseNumberBand),
    ..option(
        "--course-number-band",
        Some("N"),
        ValueKind::Integer,
        "The hundreds of the course number, a multiple of 100: 300 for courses numbered 300 to \
         399.",
    )
};

const LEVEL_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::CourseLevel),
    ..option(
        "--level",
        Some("LEVEL"),
        ValueKind::Text,
        "A course level, as RBCSP.exe filters options course-level lists the levels, in any \
         case.",
    )
};

const CREDITS_FILTER: OptionSpec = OptionSpec {
    filter_field: Some(FilterFieldId::CourseCredits),
    ..option(
        "--credits",
        Some("MIN..MAX"),
        ValueKind::CreditRange,
        "Credits from MIN to MAX, both included: 3..4, ..3 or 3..; a bound may have two \
         decimals, such as 1.5.",
    )
};

const CORE_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::CourseCoreCode),
    ..option(
        "--core",
        Some("CODE"),
        ValueKind::Text,
        "A core curriculum code, as RBCSP.exe catalog core-codes lists them, in any case. \
         --core-mode says whether a course needs any of them or all.",
    )
};

const CORE_MODE: OptionSpec = OptionSpec {
    default: Some("any"),
    ..option(
        "--core-mode",
        Some("any|all"),
        ValueKind::Enum(&[EnumValue::plain("any"), EnumValue::plain("all")]),
        "Whether a course needs any of the --core codes or all of them.",
    )
};

const PREREQUISITE_FILTER: OptionSpec = OptionSpec {
    default: Some("any"),
    filter_field: Some(FilterFieldId::CoursePrerequisite),
    ..option(
        "--prerequisite",
        Some("any|has|none-reported"),
        ValueKind::Enum(&[
            EnumValue::plain("any"),
            EnumValue::plain("has"),
            EnumValue {
                name: "none-reported",
                aliases: &["NONE_REPORTED"],
            },
        ]),
        "has keeps the courses that state a prerequisite, none-reported those that state none, \
         and any does not filter. A course whose prerequisite is not known is left out unless \
         --include-incomplete prerequisite is given.",
    )
};

const INDEX_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionIndex),
    ..option(
        "--index",
        Some("INDEX"),
        ValueKind::Text,
        "A section index: five digits, such as 09223.",
    )
};

const OPEN_STATUS_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionOpenStatus),
    ..option(
        "--open-status",
        Some("open|closed|unknown"),
        ValueKind::Enum(&[
            EnumValue::plain("open"),
            EnumValue::plain("closed"),
            EnumValue::plain("unknown"),
        ]),
        "Keep the sections whose open status is one of these values. Only fresh, certain \
         evidence decides: a section whose evidence is past its freshUntil, UNKNOWN or \
         uncertain stays in the results with match UNCERTAIN and FLT-S03 in uncertainFilters, \
         unless unknown is among the values, which is the value of exactly those sections and \
         makes them match. So a section kept for open has open seats by the instance's evidence \
         only when its match.outcome is MATCH.",
    )
};

const MODALITY_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionModality),
    ..option(
        "--modality",
        Some("in-person|online|hybrid"),
        ValueKind::Enum(&[
            EnumValue {
                name: "in-person",
                aliases: &["ON_CAMPUS_OR_IN_PERSON"],
            },
            EnumValue::plain("online"),
            EnumValue::plain("hybrid"),
        ]),
        "How a section is taught. A section whose modality is not known is left out unless \
         --include-incomplete modality is given.",
    )
};

const SYNC_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionSynchronicity),
    ..option(
        "--sync",
        Some("sync|async|mixed"),
        ValueKind::Enum(&[
            EnumValue::plain("sync"),
            EnumValue::plain("async"),
            EnumValue::plain("mixed"),
        ]),
        "Whether a section meets at set times (sync), never at set times (async), or both \
         (mixed). A section whose synchronicity is not known is left out unless \
         --include-incomplete synchronicity is given.",
    )
};

const INSTRUCTOR_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionInstructor),
    ..option(
        "--instructor",
        Some("NAME"),
        ValueKind::Text,
        "An instructor's name as RBCSP.exe filters options instructor lists it.",
    )
};

const AVAILABLE_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionAvailability),
    ..option(
        "--available",
        Some("DAY@HH:MM-HH:MM"),
        ValueKind::Window,
        "A time the student is free, such as TUE@12:00-18:00; DAY is MON to SUN and 24:00 may \
         end a day. Every meeting with a day and times must fit inside one window on each of \
         its days, start and end included, or the section is left out. Windows are not joined: \
         09:00-10:00 and 10:00-11:00 do not hold a meeting from 09:30 to 10:30. When all such \
         meetings fit and another meeting has no usable times (TBA), the section stays in the \
         results with match UNCERTAIN. A section with no meetings matches when it is \
         asynchronous and otherwise stays with match UNCERTAIN; an asynchronous meeting always \
         fits, and one marked optional is ignored. At most 64 windows.",
    )
};

const LOCATION_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionMeetingLocation),
    ..option(
        "--location",
        Some("LOCATION"),
        ValueKind::Text,
        "A meeting location, as RBCSP.exe filters options meeting-location lists them, in any \
         case. Every meeting a student travels to must be at one of the locations given, or the \
         section is left out; online and remote meetings do not count, and one marked optional \
         is ignored. A section with no meeting elsewhere stays in the results with match \
         UNCERTAIN when a meeting has no location data, or it is not known whether it is \
         attended in person. A section with no meetings matches when it is taught online and \
         otherwise stays with match UNCERTAIN.",
    )
};

const LOCATION_MODE: OptionSpec = OptionSpec {
    default: Some("any-meeting"),
    ..option(
        "--location-mode",
        Some("MODE"),
        ValueKind::Enum(&[
            EnumValue {
                name: "any-meeting",
                aliases: &["ANY_MEETING"],
            },
            EnumValue {
                name: "all-required-meetings",
                aliases: &["ALL_REQUIRED_MEETINGS"],
            },
        ]),
        "Sets meetingLocations.mode in the request. The current local query engine matches locations across all required in-person meetings for both modes. Explicit any-meeting with --location returns LOCATION_MODE_EVALUATED_AS_ALL_REQUIRED.",
    )
};

const EXAM_FILTER: OptionSpec = OptionSpec {
    repeatable: true,
    filter_field: Some(FilterFieldId::SectionExam),
    ..option(
        "--exam",
        Some("CODE"),
        ValueKind::Text,
        "An exam code, as RBCSP.exe filters options exam-code lists them, in any case.",
    )
};

const PERMISSION_FILTER: OptionSpec = OptionSpec {
    default: Some("any"),
    filter_field: Some(FilterFieldId::SectionPermission),
    ..option(
        "--permission",
        Some("any|required|not-required"),
        ValueKind::Enum(&[
            EnumValue::plain("any"),
            EnumValue::plain("required"),
            EnumValue {
                name: "not-required",
                aliases: &["NOT_REQUIRED"],
            },
        ]),
        "required keeps the sections that need a special permission number to add, \
         not-required those that do not, and any does not filter.",
    )
};

const INCLUDE_INCOMPLETE: OptionSpec = OptionSpec {
    repeatable: true,
    ..option(
        "--include-incomplete",
        Some("FILTERS"),
        ValueKind::EnumList(&[
            EnumValue::plain("prerequisite"),
            EnumValue::plain("modality"),
            EnumValue::plain("synchronicity"),
        ]),
        "Keep, with match UNCERTAIN, the results whose prerequisite, modality or synchronicity \
         is not known instead of leaving them out, for the filters named, separated by commas.",
    )
};

const PAGE: OptionSpec = OptionSpec {
    default: Some("1"),
    min: Some("1"),
    max: Some("1000000"),
    ..option(
        "--page",
        Some("N"),
        ValueKind::Integer,
        "The page of results to return, from 1.",
    )
};

const PAGE_SIZE_TEXT: &str = "How many results a page holds; the instance accepts 1 to 200.";

const COURSE_SORT: OptionSpec = OptionSpec {
    default: Some("relevance:desc"),
    ..option(
        "--sort",
        Some("FIELD[:asc|desc]"),
        ValueKind::Enum(&[
            EnumValue {
                name: "relevance:desc",
                aliases: &["relevance", "RELEVANCE:DESCENDING"],
            },
            EnumValue {
                name: "relevance:asc",
                aliases: &["RELEVANCE:ASCENDING"],
            },
            EnumValue {
                name: "course:asc",
                aliases: &["course", "COURSE_IDENTIFIER", "COURSE_IDENTIFIER:ASCENDING"],
            },
            EnumValue {
                name: "course:desc",
                aliases: &["COURSE_IDENTIFIER:DESCENDING"],
            },
            EnumValue {
                name: "title:asc",
                aliases: &["title", "TITLE:ASCENDING"],
            },
            EnumValue {
                name: "title:desc",
                aliases: &["TITLE:DESCENDING"],
            },
        ]),
        "The order: relevance to the keywords, the course code, or the title, ascending (asc) \
         or descending (desc). Without a direction, relevance sorts descending, best match \
         first, and the others ascending. Courses that match every filter come first.",
    )
};

const SECTION_SORT: OptionSpec = OptionSpec {
    default: Some("index:asc"),
    ..option(
        "--sort",
        Some("FIELD[:asc|desc]"),
        ValueKind::Enum(&[
            EnumValue {
                name: "index:asc",
                aliases: &["index", "SECTION_INDEX", "SECTION_INDEX:ASCENDING"],
            },
            EnumValue {
                name: "index:desc",
                aliases: &["SECTION_INDEX:DESCENDING"],
            },
            EnumValue {
                name: "number:asc",
                aliases: &["number", "SECTION_NUMBER", "SECTION_NUMBER:ASCENDING"],
            },
            EnumValue {
                name: "number:desc",
                aliases: &["SECTION_NUMBER:DESCENDING"],
            },
            EnumValue {
                name: "course:asc",
                aliases: &["course", "COURSE_IDENTIFIER", "COURSE_IDENTIFIER:ASCENDING"],
            },
            EnumValue {
                name: "course:desc",
                aliases: &["COURSE_IDENTIFIER:DESCENDING"],
            },
            EnumValue {
                name: "open:desc",
                aliases: &["open", "OPEN_STATUS", "OPEN_STATUS:DESCENDING"],
            },
            EnumValue {
                name: "open:asc",
                aliases: &["OPEN_STATUS:ASCENDING"],
            },
        ]),
        "The order: the section index, the section number, the course code, or the open status, \
         ascending (asc) or descending (desc). open:desc lists OPEN sections first and CLOSED \
         ones last. Without a direction, open and OPEN_STATUS sort descending and the others \
         ascending. Sections that match every filter come first.",
    )
};

/// The filters of `courses search` and `sections search`, one option for
/// each filter field of the query contract, and the paging options.
const COURSE_SEARCH_OPTIONS: &[OptionSpec] = &[
    TERM_FILTER,
    CAMPUS_FILTER,
    SUBJECT_FILTER,
    KEYWORD_FILTER,
    NUMBER_BAND_FILTER,
    LEVEL_FILTER,
    CREDITS_FILTER,
    CORE_FILTER,
    CORE_MODE,
    PREREQUISITE_FILTER,
    INDEX_FILTER,
    OPEN_STATUS_FILTER,
    MODALITY_FILTER,
    SYNC_FILTER,
    INSTRUCTOR_FILTER,
    AVAILABLE_FILTER,
    LOCATION_FILTER,
    LOCATION_MODE,
    EXAM_FILTER,
    PERMISSION_FILTER,
    INCLUDE_INCOMPLETE,
    COURSE_SORT,
    PAGE,
    OptionSpec {
        default: Some("10"),
        min: Some("1"),
        max: Some("200"),
        ..option("--page-size", Some("N"), ValueKind::Integer, PAGE_SIZE_TEXT)
    },
    OptionSpec {
        default: Some("5"),
        min: Some("0"),
        max: Some("200"),
        ..option(
            "--sections-per-course",
            Some("N"),
            ValueKind::Integer,
            "How many of each course's sections sample lists, with their open status; the \
             counts in sections cover all of them.",
        )
    },
];

const SECTION_SEARCH_OPTIONS: &[OptionSpec] = &[
    TERM_FILTER,
    CAMPUS_FILTER,
    SUBJECT_FILTER,
    KEYWORD_FILTER,
    NUMBER_BAND_FILTER,
    LEVEL_FILTER,
    CREDITS_FILTER,
    CORE_FILTER,
    CORE_MODE,
    PREREQUISITE_FILTER,
    INDEX_FILTER,
    OPEN_STATUS_FILTER,
    MODALITY_FILTER,
    SYNC_FILTER,
    INSTRUCTOR_FILTER,
    AVAILABLE_FILTER,
    LOCATION_FILTER,
    LOCATION_MODE,
    EXAM_FILTER,
    PERMISSION_FILTER,
    INCLUDE_INCOMPLETE,
    SECTION_SORT,
    PAGE,
    OptionSpec {
        default: Some("20"),
        min: Some("1"),
        max: Some("200"),
        ..option("--page-size", Some("N"), ValueKind::Integer, PAGE_SIZE_TEXT)
    },
];

const FILTER_OPTIONS_FIELDS: ValueKind = ValueKind::Enum(&[
    EnumValue::plain("keyword"),
    EnumValue {
        name: "course-number-band",
        aliases: &["COURSE_NUMBER_BAND"],
    },
    EnumValue {
        name: "course-level",
        aliases: &["COURSE_LEVEL"],
    },
    EnumValue::plain("instructor"),
    EnumValue {
        name: "meeting-location",
        aliases: &["MEETING_LOCATION"],
    },
    EnumValue {
        name: "exam-code",
        aliases: &["EXAM_CODE"],
    },
]);

/// The section-key argument of `sections show` and `open status`.
const SECTION_KEY_TEXT: &str = "A section written TERM/CAMPUS/INDEX, such as 92026/NB/09223; TERM \
                                takes every form --term takes and CAMPUS is read in upper case.";

// The error codes of the query commands, in the order their help lists them:
// the command line's own first, then the instance's, then those about its
// answer.
const USAGE: ErrorCode = ErrorCode::Cli(CliErrorCode::UsageError);
const NOT_RUNNING: ErrorCode = ErrorCode::Cli(CliErrorCode::InstanceNotRunning);
const START_FAILED: ErrorCode = ErrorCode::Cli(CliErrorCode::InstanceStartFailed);
const START_TIMEOUT: ErrorCode = ErrorCode::Cli(CliErrorCode::InstanceStartTimeout);
const UNREACHABLE: ErrorCode = ErrorCode::Cli(CliErrorCode::InstanceUnreachable);
const EXITED: ErrorCode = ErrorCode::Cli(CliErrorCode::InstanceExited);
const TOO_LARGE: ErrorCode = ErrorCode::Cli(CliErrorCode::OutputTooLarge);
const MALFORMED: ErrorCode = ErrorCode::Cli(CliErrorCode::ResponseMalformed);
const INTERNAL: ErrorCode = ErrorCode::Cli(CliErrorCode::Internal);
const HOST_REFUSED: ErrorCode = ErrorCode::Shared(ApiErrorCode::MalformedRequest);
const INVALID_FILTER: ErrorCode = ErrorCode::Shared(ApiErrorCode::InvalidFilter);
const NOT_OFFERED: ErrorCode = ErrorCode::Cli(CliErrorCode::TermNotOffered);
const NOT_PULLED: ErrorCode = ErrorCode::Cli(CliErrorCode::TermNotPulled);
const CATALOG_NOT_READY: ErrorCode = ErrorCode::Shared(ApiErrorCode::CatalogNotReady);
const NOT_READY: ErrorCode = ErrorCode::Shared(ApiErrorCode::SearchDataNotReady);
const DISCOVERY: ErrorCode = ErrorCode::Cli(CliErrorCode::DiscoveryNotReady);
const UNAVAILABLE: ErrorCode = ErrorCode::Shared(ApiErrorCode::UpstreamUnavailable);
const SERVER_FAILED: ErrorCode = ErrorCode::Shared(ApiErrorCode::InternalError);

/// What a query command reads first when its TERM is current or next, and
/// what it reads to judge an answer that something is not ready.
const STATUS_READ: &str = "GET /api/v1/service/status first when TERM is current or next, and \
                           after an answer that the term, a campus or its data is not ready, to \
                           tell whether waiting can help";

/// How the catalog commands check their term and campuses.
const CATALOG_CHECK_TEXT: &str = "The instance first checks the term and campuses as it checks \
                                  those of a search, and the command ends the way a search does: \
                                  INVALID_FILTER or TERM_NOT_OFFERED (exit 4) for a term or \
                                  campus it does not offer, SEARCH_DATA_NOT_READY (exit 6) after \
                                  --wait-ready for one whose course data is still being prepared, \
                                  TERM_NOT_PULLED (exit 4) for a term awaiting terms pull, and \
                                  DISCOVERY_NOT_READY (exit 6) before its first listing of \
                                  terms. A list is never given for a campus whose data is not \
                                  ready.";

const CATALOG_CHECK_ROUTE: &str = "POST /api/v1/query/validate-dynamic-filters with the term and \
                                   campuses alone, which the instance checks as it checks a \
                                   search's";

const LOCAL_READ_ERRORS: &[ErrorCode] = &[
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    MALFORMED,
    TOO_LARGE,
    INTERNAL,
    ErrorCode::Local(LocalApiErrorCode::StorageBusy),
    ErrorCode::Local(LocalApiErrorCode::InternalError),
];
const WATCH_ADD_ERRORS: &[ErrorCode] = &[
    ErrorCode::Cli(CliErrorCode::TermOutOfRange),
    ErrorCode::Cli(CliErrorCode::PackageUnverified),
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    MALFORMED,
    TOO_LARGE,
    INTERNAL,
    ErrorCode::Local(LocalApiErrorCode::StorageBusy),
    ErrorCode::Local(LocalApiErrorCode::InternalError),
    ErrorCode::Local(LocalApiErrorCode::InvalidLocalState),
    ErrorCode::Local(LocalApiErrorCode::StorageFull),
    ErrorCode::Cli(CliErrorCode::StaleGeneration),
    ErrorCode::Cli(CliErrorCode::StaleRevision),
    ErrorCode::Cli(CliErrorCode::AuthorityFull),
    ErrorCode::Cli(CliErrorCode::LimitExceeded),
    ErrorCode::Cli(CliErrorCode::MutationIdConflict),
];
// Removing a saved watch remains possible after the term leaves the window.
const WATCH_REMOVE_ERRORS: &[ErrorCode] = WATCH_ADD_ERRORS.split_first().unwrap().1;
const WATCH_WAIT_ERRORS: &[ErrorCode] = &[
    ErrorCode::Cli(CliErrorCode::PackageUnverified),
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    MALFORMED,
    TOO_LARGE,
    INTERNAL,
    ErrorCode::Local(LocalApiErrorCode::StorageBusy),
    ErrorCode::Local(LocalApiErrorCode::InternalError),
    ErrorCode::Local(LocalApiErrorCode::InvalidLocalState),
    ErrorCode::Local(LocalApiErrorCode::StorageFull),
    ErrorCode::Cli(CliErrorCode::StaleGeneration),
    ErrorCode::Cli(CliErrorCode::StaleRevision),
    ErrorCode::Cli(CliErrorCode::AuthorityFull),
    ErrorCode::Cli(CliErrorCode::LimitExceeded),
    ErrorCode::Cli(CliErrorCode::MutationIdConflict),
    INVALID_FILTER,
    NOT_READY,
    NOT_PULLED,
    NOT_OFFERED,
    DISCOVERY,
    CATALOG_NOT_READY,
    UNAVAILABLE,
    SERVER_FAILED,
    ErrorCode::Cli(CliErrorCode::SectionsNotFound),
    ErrorCode::Cli(CliErrorCode::NotWatchable),
    ErrorCode::Cli(CliErrorCode::NotInWatchList),
    ErrorCode::Cli(CliErrorCode::WaitTimeout),
    ErrorCode::Cli(CliErrorCode::WaitInterrupted),
];
const WATCH_EVENT_ERRORS: &[ErrorCode] = &[
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    MALFORMED,
    TOO_LARGE,
    INTERNAL,
    ErrorCode::Cli(CliErrorCode::WaitInterrupted),
];
const WATCH_CONTROL_ERRORS: &[ErrorCode] = &[
    ErrorCode::Cli(CliErrorCode::PackageUnverified),
    ErrorCode::Cli(CliErrorCode::ReceiptsUnsupported),
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    MALFORMED,
    TOO_LARGE,
    INTERNAL,
    ErrorCode::Local(LocalApiErrorCode::StorageBusy),
    ErrorCode::Local(LocalApiErrorCode::InternalError),
    ErrorCode::Cli(CliErrorCode::WatchNotActive),
    ErrorCode::Cli(CliErrorCode::EpisodeActionRejected),
    ErrorCode::Cli(CliErrorCode::WatchTargetNotFound),
    ErrorCode::Cli(CliErrorCode::WaitInterrupted),
];

/// The error codes of `courses search` and `sections search`.
const SEARCH_ERRORS: &[ErrorCode] = &[
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    INVALID_FILTER,
    ErrorCode::Shared(ApiErrorCode::InvalidFilterOption),
    NOT_OFFERED,
    NOT_PULLED,
    CATALOG_NOT_READY,
    NOT_READY,
    DISCOVERY,
    UNAVAILABLE,
    SERVER_FAILED,
    TOO_LARGE,
    MALFORMED,
    INTERNAL,
];

/// The error codes of `catalog subjects` and `catalog core-codes`.
const CATALOG_ERRORS: &[ErrorCode] = &[
    USAGE,
    NOT_RUNNING,
    START_FAILED,
    START_TIMEOUT,
    UNREACHABLE,
    EXITED,
    HOST_REFUSED,
    INVALID_FILTER,
    NOT_OFFERED,
    NOT_PULLED,
    CATALOG_NOT_READY,
    NOT_READY,
    DISCOVERY,
    UNAVAILABLE,
    SERVER_FAILED,
    TOO_LARGE,
    MALFORMED,
    INTERNAL,
];

const KEY: PositionalSpec = PositionalSpec {
    name: "KEY",
    kind: ValueKind::SectionKey,
    required: true,
    repeatable: false,
    description: SECTION_KEY_TEXT,
};
const KEYS: PositionalSpec = PositionalSpec {
    repeatable: true,
    ..KEY
};
const OPTIONAL_KEY: PositionalSpec = PositionalSpec {
    required: false,
    ..KEY
};
const TERM_POS: PositionalSpec = PositionalSpec {
    name: "TERM",
    kind: ValueKind::Term,
    required: true,
    repeatable: false,
    description: TERM_TEXT,
};
const ONE_CAMPUS: OptionSpec = OptionSpec {
    required: true,
    ..option(
        "--campus",
        Some("CAMPUS"),
        ValueKind::Campus,
        "One product campus.",
    )
};
const MODE: OptionSpec = OptionSpec {
    default: Some("one-shot"),
    ..option(
        "--mode",
        Some("MODE"),
        ValueKind::Enum(&[
            EnumValue {
                name: "one-shot",
                aliases: &["ONE_SHOT"],
            },
            EnumValue::plain("continuous"),
        ]),
        "Notification mode for each section.",
    )
};
const MAX_AUDIBLE: OptionSpec = OptionSpec {
    default: Some("3"),
    min: Some("1"),
    max: Some("9007199254740991"),
    ..option(
        "--max-audible",
        Some("N"),
        ValueKind::Integer,
        "Maximum number of audible starts.",
    )
};
const CONTINUOUS_DURATION: OptionSpec = OptionSpec {
    default: Some("10m"),
    ..option(
        "--continuous-duration",
        Some("DURATION|unlimited"),
        ValueKind::DurationOrUnlimited,
        "Duration of a continuous alert.",
    )
};
const MAX_AGE: OptionSpec = OptionSpec {
    default: Some("60s"),
    ..option(
        "--max-age",
        Some("DURATION"),
        ValueKind::Duration,
        "Maximum age of OPEN evidence accepted at the start.",
    )
};
const MAX_RECONNECTS: OptionSpec = OptionSpec {
    default: Some("3"),
    ..option(
        "--max-reconnects",
        Some("N"),
        ValueKind::Integer,
        "Maximum number of reconnection attempts.",
    )
};
const SECTIONS: OptionSpec = OptionSpec {
    repeatable: true,
    ..option(
        "--section",
        Some("KEY"),
        ValueKind::SectionKey,
        "Only emit events for these section keys. Accepts multiple keys.",
    )
};
const EPISODE: OptionSpec = option(
    "--episode",
    Some("UUID"),
    ValueKind::Uuid,
    "Episode identifier from watch events.",
);
const REQUIRED_EPISODE: OptionSpec = OptionSpec {
    required: true,
    ..EPISODE
};
const ALERT: OptionSpec = OptionSpec {
    required: true,
    ..option(
        "--alert",
        Some("UUID"),
        ValueKind::Uuid,
        "Alert identifier from watch events.",
    )
};
const WATCH_ID: OptionSpec = option(
    "--watch-id",
    Some("UUID"),
    ValueKind::Uuid,
    "Active watch identifier. Defaults to the current materialized watch.",
);
const INCLUDE_REMOVED: OptionSpec = option(
    "--include-removed",
    None,
    ValueKind::Flag,
    "Include records with a null policy.",
);
const STREAM: OptionSpec = option(
    "--stream",
    None,
    ValueKind::Flag,
    "Write process events as JSON Lines.",
);
const NO_ADD: OptionSpec = option(
    "--no-add",
    None,
    ValueKind::Flag,
    "Require every section to have a saved watch policy.",
);
const REMOVE_ADDED: OptionSpec = option(
    "--remove-added",
    None,
    ValueKind::Flag,
    "Remove watches added by this wait if their revisions still match. Cancellation (Ctrl+C) stops further persistent writes. Check desiredWatch.unverified and cleanupError with RBCSP.exe watch list.",
);
const ALL_EPISODES: OptionSpec = option(
    "--all",
    None,
    ValueKind::Flag,
    "Acknowledge all active continuous episodes.",
);
const VALIDATION_OPTIONS: &[OptionSpec] = &[
    TERM_FILTER,
    CAMPUS_FILTER,
    SUBJECT_FILTER,
    KEYWORD_FILTER,
    NUMBER_BAND_FILTER,
    LEVEL_FILTER,
    CREDITS_FILTER,
    CORE_FILTER,
    CORE_MODE,
    PREREQUISITE_FILTER,
    INDEX_FILTER,
    OPEN_STATUS_FILTER,
    MODALITY_FILTER,
    SYNC_FILTER,
    INSTRUCTOR_FILTER,
    AVAILABLE_FILTER,
    LOCATION_FILTER,
    LOCATION_MODE,
    EXAM_FILTER,
    PERMISSION_FILTER,
    INCLUDE_INCOMPLETE,
];

static COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::Help,
        words: &["help"],
        phase: "P1",
        summary: "Print text help for every command, or for the command named.",
        description: &[
            "Prints English text: the commands, the global options, the exit codes and typical \
             calls; with a command named, every option of that command with its values and \
             examples.",
            "-h or --help after any command prints the help of that command, and RBCSP.exe -h or \
             RBCSP.exe --help is RBCSP.exe help. help reads no instance and starts nothing.",
        ],
        positionals: &[PositionalSpec {
            name: "COMMAND",
            kind: ValueKind::CommandWords,
            required: false,
            repeatable: true,
            description: "The command to describe, such as instance start.",
        }],
        options: &[],
        global_options: &[],
        output_format: OutputFormat::Text,
        output: "Plain text on stdout, exit 0. A COMMAND that names no command is answered with \
                 one JSON document instead: UNKNOWN_COMMAND, exit 2.",
        maps_to: &["No request: the text is generated from the command table."],
        examples: &[
            "RBCSP.exe help",
            "RBCSP.exe help instance start",
            "RBCSP.exe instance stop --help",
        ],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::UsageError),
            ErrorCode::Cli(CliErrorCode::UnknownCommand),
        ],
    },
    CommandSpec {
        id: CommandId::Describe,
        words: &["describe"],
        phase: "P1",
        summary: "Print every command, option, exit code and error code as one JSON document.",
        description: &[
            "The machine-readable form of help: every command with its arguments, their kinds, \
             defaults, values and ranges, the global options it accepts, its output and the \
             error codes it can end with; every exit code with the next action it calls for; and \
             every error code with its exit code, whether repeating the command can succeed, and \
             a fixed hint.",
            "describe reads no instance and starts nothing.",
        ],
        positionals: &[],
        options: &[],
        global_options: OUTPUT_OPTIONS,
        output_format: OutputFormat::Json,
        output: "data: {cliContract, release, invocation, globalOptions, commands, exitCodes, \
                 errorCodes}.",
        maps_to: &["No request: generated from the command table and the error code sets."],
        examples: &["RBCSP.exe describe", "RBCSP.exe describe --pretty"],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::UsageError),
            ErrorCode::Cli(CliErrorCode::Internal),
        ],
    },
    CommandSpec {
        id: CommandId::Version,
        words: &["version"],
        phase: "P1",
        summary: "Print the release and the version of every contract the output depends on.",
        description: &[
            "A changed contract version tells a caller that the structure of some output may \
             have changed. version reads no instance and starts nothing.",
            "RBCSP.exe --version is the same command.",
        ],
        positionals: &[],
        options: &[],
        global_options: OUTPUT_OPTIONS,
        output_format: OutputFormat::Json,
        output: "data: {release, cliContract, contracts: {apiProtocol, query, open, catalog, \
                 serviceStatus, watch, desiredWatch, localInstance}}.",
        maps_to: &["No request."],
        examples: &["RBCSP.exe version", "RBCSP.exe --version"],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::UsageError),
            ErrorCode::Cli(CliErrorCode::Internal),
        ],
    },
    CommandSpec {
        id: CommandId::InstanceStatus,
        words: &["instance", "status"],
        phase: "P1",
        summary: "Report whether the instance of this package is running, without starting one.",
        description: &[
            "Reads data\\rbcsp.instance.lock next to RBCSP.exe, the record of this package, and \
             asks the instance at the address it names about itself. Nothing is started and no \
             data folder is created. The installation digest is checked against the canonical package directory. A record pointing to another package reports FOREIGN_PACKAGE. Older instances without this digest serve compatible reads with an INSTANCE_RELEASE_MISMATCH warning.",
            "A running instance is reported with its mode (BROWSER when a person started it, \
             HEADLESS when it was started for a client), whether it is exiting, its process ID, \
             start time, open pages and watch connections, and, for a headless instance, the \
             earliest time it exits if nothing uses it. Asking is an API request: it starts the \
             idle period of a headless instance again, so with nothing attached that time is the \
             idle period from now.",
            "When none is running, lockRecord says what the record holds: ABSENT, no record; \
             EMPTY, an instance has taken the package and is still starting, or one ended before \
             it wrote its address; INVALID, not an address an instance writes; UNHEALTHY, an \
             address where no instance answers. FOREIGN_PACKAGE identifies an address served by a different installation.",
        ],
        positionals: &[],
        options: &[],
        global_options: INSTANCE_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Running: data {running: true, origin, mode, lifecycle, release, pid, startedAt, \
                 pages, watchConnections, idleExit, unknownFields}. Not running: data {running: \
                 false, lockRecord: ABSENT|EMPTY|INVALID|UNHEALTHY|FOREIGN_PACKAGE}. Both exit 0.",
        maps_to: &[
            "data\\rbcsp.instance.lock, read without locking it",
            "GET /api/v1/local/instance",
            "GET / when the instance predates /api/v1/local/instance",
        ],
        examples: &["RBCSP.exe instance status"],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::UsageError),
            ErrorCode::Cli(CliErrorCode::ResponseMalformed),
            ErrorCode::Cli(CliErrorCode::OutputTooLarge),
            ErrorCode::Cli(CliErrorCode::Internal),
        ],
    },
    CommandSpec {
        id: CommandId::InstanceStart,
        words: &["instance", "start"],
        phase: "P1",
        summary: "Make sure an instance is running, starting a headless one if none is.",
        description: &[
            "Uses the instance that is already running, whatever its mode. When none is, starts \
             RBCSP.exe serve --headless in the background without opening a browser, then asks \
             every 100 ms until it answers or the start timeout passes. One call starts at most \
             one instance, and none once the start timeout has passed; when several calls start \
             at once, one instance wins and every call reports it.",
            "A headless instance exits by itself once it has had no page, no watch connection \
             and no API request (a request to a path under /api/) for its idle period. Every \
             command that reaches it, instance status included, is an API request and starts \
             that period again.",
        ],
        positionals: &[],
        options: &[OptionSpec {
            name: "--idle-exit",
            value_name: Some("DURATION"),
            kind: ValueKind::Duration,
            required: false,
            repeatable: false,
            default: Some("10m"),
            min: Some(IDLE_EXIT_MIN),
            max: Some(IDLE_EXIT_MAX),
            filter_field: None,
            description: "The idle period of an instance this call starts. An instance that is \
                          already running keeps its own.",
        }],
        global_options: INSTANCE_START_OPTIONS,
        output_format: OutputFormat::Json,
        output: "data: the fields of instance status for the running instance, plus \
                 launchedByThisCall and waitedMilliseconds. When the start timeout passes first: \
                 INSTANCE_START_TIMEOUT, exit 3, with data {launchedByThisCall}; an instance this \
                 call launched may still finish starting.",
        maps_to: &[
            "The discovery of instance status",
            "Windows: powershell.exe -NoProfile -NonInteractive -Command Start-Process RBCSP.exe \
             serve --headless -WindowStyle Hidden",
            "Other systems: RBCSP.exe serve --headless in a new process group with null standard \
             streams",
            "GET /api/v1/local/instance until lifecycle is RUNNING",
        ],
        examples: &[
            "RBCSP.exe instance start",
            "RBCSP.exe instance start --idle-exit 30m --start-timeout 90s",
        ],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::PackageUnverified),
            ErrorCode::Cli(CliErrorCode::UsageError),
            ErrorCode::Cli(CliErrorCode::InstanceStartFailed),
            ErrorCode::Cli(CliErrorCode::InstanceStartTimeout),
            ErrorCode::Cli(CliErrorCode::ResponseMalformed),
            ErrorCode::Cli(CliErrorCode::OutputTooLarge),
            ErrorCode::Cli(CliErrorCode::Internal),
        ],
    },
    CommandSpec {
        id: CommandId::InstanceStop,
        words: &["instance", "stop"],
        phase: "P1",
        summary: "Ask the instance to exit in order, and wait until it has.",
        description: &[
            "Refuses with INSTANCE_IN_USE while a page is open on the instance, unless --force is \
             given; with --force the page loses its connection. Otherwise sends the exit request \
             a page's exit control sends, and waits until the instance has removed its record. \
             stopped true says the instance found at the start has gone; the exit request is \
             never sent on to another instance that took the package meanwhile.",
            "An instance that is still starting, with an empty record, is waited for until --wait \
             passes and then stopped the same way. An instance that is not running is not an \
             error: data says stopped false with reason NOT_RUNNING.",
        ],
        positionals: &[],
        options: &[
            OptionSpec {
                name: "--force",
                value_name: None,
                kind: ValueKind::Flag,
                required: false,
                repeatable: false,
                default: None,
                min: None,
                max: None,
                filter_field: None,
                description: "Stop the instance even while a page is open on it.",
            },
            OptionSpec {
                name: "--wait",
                value_name: Some("DURATION"),
                kind: ValueKind::Duration,
                required: false,
                repeatable: false,
                default: Some("20s"),
                min: Some("1s"),
                max: Some("24h"),
                filter_field: None,
                description: "How long to wait for the instance to finish exiting, including \
                              the wait for one still starting to write its address. --timeout \
                              still bounds the whole command.",
            },
        ],
        global_options: INSTANCE_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Stopped: data {stopped: true, waitedMilliseconds}. Not running: data {stopped: \
                 false, reason: NOT_RUNNING, lockRecord}, exit 0. A page open without --force: \
                 INSTANCE_IN_USE, exit 4, with data {pages}. Still exiting, or still starting, \
                 when --wait passes: INSTANCE_STOP_TIMEOUT, exit 3.",
        maps_to: &[
            "GET /api/v1/local/instance for the pages and the session",
            "POST /api/v1/local/exit, answered 204",
            "data\\rbcsp.instance.lock until it is removed",
        ],
        examples: &[
            "RBCSP.exe instance stop",
            "RBCSP.exe instance stop --force --wait 30s",
        ],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::PackageUnverified),
            ErrorCode::Cli(CliErrorCode::UsageError),
            ErrorCode::Cli(CliErrorCode::InstanceInUse),
            ErrorCode::Cli(CliErrorCode::InstanceStopTimeout),
            ErrorCode::Cli(CliErrorCode::InstanceUnreachable),
            ErrorCode::Shared(ApiErrorCode::MalformedRequest),
            ErrorCode::Local(LocalApiErrorCode::StorageBusy),
            ErrorCode::Cli(CliErrorCode::ResponseMalformed),
            ErrorCode::Cli(CliErrorCode::OutputTooLarge),
            ErrorCode::Cli(CliErrorCode::Internal),
        ],
    },
    CommandSpec {
        id: CommandId::Serve,
        words: &["serve"],
        phase: "P1",
        summary: "Run a headless instance in this process until it exits.",
        description: &[
            "This is the instance that instance start launches, and one a caller can keep \
             running from a background job of its own. No browser is opened. The instance exits \
             after its idle period with no page, no watch connection and no API request, on \
             RBCSP.exe instance stop, or on Ctrl+C.",
            "When another instance of this package is already running, serve waits up to 5 \
             seconds for it to answer and exits 0 without starting a second one. If that \
             instance lets the package go within those 5 seconds, as one at the end of its \
             shutdown does, serve takes the package and runs instead; if it does neither, serve \
             exits 1. Its console text is meant for people and is not part of the interface.",
        ],
        positionals: &[],
        options: &[
            OptionSpec {
                name: "--headless",
                value_name: None,
                kind: ValueKind::Flag,
                required: true,
                repeatable: false,
                default: None,
                min: None,
                max: None,
                filter_field: None,
                description: "Run without a browser; serve has no other mode.",
            },
            OptionSpec {
                name: "--idle-exit",
                value_name: Some("DURATION"),
                kind: ValueKind::Duration,
                required: false,
                repeatable: false,
                default: Some("10m"),
                min: Some(IDLE_EXIT_MIN),
                max: Some(IDLE_EXIT_MAX),
                filter_field: None,
                description: "How long the instance may go without a page, a watch connection \
                              or an API request before it exits.",
            },
        ],
        global_options: &[],
        output_format: OutputFormat::Console,
        output: "Console text while it runs, which is not part of the interface; exit 0 when it \
                 exits normally or defers to a running instance, 1 when it cannot start, with the \
                 reason on stderr. A command line serve does not accept is answered with one JSON \
                 document instead: USAGE_ERROR, exit 2.",
        maps_to: &[
            "The local runtime in headless mode: no browser, and the idle exit instead of the \
             page countdown",
        ],
        examples: &[
            "RBCSP.exe serve --headless",
            "RBCSP.exe serve --headless --idle-exit 2h",
        ],
        error_codes: &[ErrorCode::Cli(CliErrorCode::UsageError)],
    },
    CommandSpec {
        id: CommandId::ServiceStatus,
        words: &["service", "status"],
        phase: "P1",
        summary: "Report whether the instance's course data is ready, by term and campus.",
        description: &[
            "Reads the service status the browser page shows: the overall level; whether the \
             instance has listed the terms and campuses it offers; the term window, with the \
             current term, the next term and every term the instance offers; and for each term \
             and campus (a target) whether its search data can be used, what is being fetched, \
             when it was last complete and when the next attempt is due.",
            "The instance keeps its listing in its data folder, so discovery.availability is \
             UNAVAILABLE_NO_FIRST_SUCCESS only until the first listing in a data folder that has \
             never had one, as in a new package. Until then the instance serves no term, and the \
             other query commands wait for the listing for --wait-ready and end with \
             DISCOVERY_NOT_READY (exit 6).",
            "After it, a command on a target that is not usable waits for --wait-ready and ends \
             with SEARCH_DATA_NOT_READY (exit 6). The instance prepares the current term and the \
             next two terms automatically (autoManaged is true). A target of an earlier term in \
             the window is usable only after the term is pulled, and while nothing is \
             downloading it a command ends at once with TERM_NOT_PULLED (exit 4). label writes a \
             term ID as a season and year, such as Fall 2026 for 92026.",
        ],
        positionals: &[],
        options: &[
            OptionSpec {
                required: false,
                ..TERM_OPTION
            },
            CAMPUS_LIST,
        ],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {observedAt, level, discovery: {availability, lastSuccessAt, \
                 errorCode}, termWindow: {currentTerm, nextTerm, visibleTerms: [{term, label, \
                 relativeOffset, publication, autoManaged, manualPullAllowed, watchable, \
                 unknownFields}]}, targets: [{target, usable, snapshotAvailability, workState, \
                 stage, lastCompleteAt, nextRetryAt, errorCode}], issues: [{component, target, \
                 code, severity, recovery, retryAt}]}; a target is written TERM/CAMPUS. Full: \
                 the instance's ServiceStatusV2 unchanged.",
        maps_to: &[
            "POST /api/v1/catalog/discovery to expand --term when --campus is omitted",
            "With --term, authenticated GET with activeTerm and one activeCampus per requested or offered campus.",
            "GET /api/v1/service/status, without activeTerm and activeCampus",
        ],
        examples: &[
            "RBCSP.exe service status --term current --campus NB",
            "RBCSP.exe service status",
            "RBCSP.exe service status --view full --pretty",
        ],
        error_codes: &[
            USAGE,
            NOT_RUNNING,
            START_FAILED,
            START_TIMEOUT,
            UNREACHABLE,
            EXITED,
            HOST_REFUSED,
            INVALID_FILTER,
            DISCOVERY,
            NOT_OFFERED,
            UNAVAILABLE,
            TOO_LARGE,
            MALFORMED,
            INTERNAL,
        ],
    },
    CommandSpec {
        id: CommandId::CatalogSubjects,
        words: &["catalog", "subjects"],
        phase: "P1",
        summary: "List the subject codes and names of a term, for --subject.",
        description: &[
            "Reads the subject dictionary of the term, on the campuses given or on every campus \
             the instance offers for the term, and keeps the subjects whose code or name \
             contains --query, ignoring case. Each subject is listed for each campus that has \
             it.",
            CATALOG_CHECK_TEXT,
        ],
        positionals: &[],
        options: &[TERM_OPTION, CAMPUS_LIST, CATALOG_QUERY, CATALOG_LIMIT],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "data {term, campuses, items: [{campus, code, label, unknownFields}], \
                 moreAvailable}, and truncated when --max-bytes left items out. campuses are the \
                 campuses the items cover; moreAvailable is true when more subjects match than \
                 --limit returned.",
        maps_to: &[
            CATALOG_CHECK_ROUTE,
            "POST /api/v1/catalog/discovery: subjects",
            STATUS_READ,
        ],
        examples: &[
            "RBCSP.exe catalog subjects --term current --campus NB --query computer",
            "RBCSP.exe catalog subjects --term 92026 --limit 500",
        ],
        error_codes: CATALOG_ERRORS,
    },
    CommandSpec {
        id: CommandId::CatalogCoreCodes,
        words: &["catalog", "core-codes"],
        phase: "P1",
        summary: "List the core curriculum codes of a term and what they stand for, for --core.",
        description: &[
            "Reads the core code dictionaries derived from the published course data of the \
             term, on the campuses given or on every campus the instance offers for the term, \
             and keeps the codes whose code or description contains --query, ignoring case. A \
             code that several campuses describe the same way is listed once, with those \
             campuses.",
            CATALOG_CHECK_TEXT,
        ],
        positionals: &[],
        options: &[TERM_OPTION, CAMPUS_LIST, CATALOG_QUERY, CATALOG_LIMIT],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "data {term, campuses, items: [{code, description, campuses, unknownFields}], \
                 moreAvailable}, and truncated when --max-bytes left items out. The campuses of \
                 data are the campuses the items cover; moreAvailable is true when more codes \
                 match than --limit returned.",
        maps_to: &[
            CATALOG_CHECK_ROUTE,
            "POST /api/v1/catalog/discovery: coreCodeDictionaries",
            STATUS_READ,
        ],
        examples: &[
            "RBCSP.exe catalog core-codes --term current --campus NB",
            "RBCSP.exe catalog core-codes --term fall-2026 --query writing",
        ],
        error_codes: CATALOG_ERRORS,
    },
    CommandSpec {
        id: CommandId::FiltersOptions,
        words: &["filters", "options"],
        phase: "P1",
        summary: "List the values a filter offers in a term: keywords, number bands, levels, \
                  instructors, locations or exam codes.",
        description: &[
            "FIELD names the filter: keyword for --keyword, course-number-band for \
             --course-number-band, course-level for --level, instructor for --instructor, \
             meeting-location for --location and exam-code for --exam. The values come from the \
             course data of the term on the campuses given.",
            "--query keeps the values that contain it, ignoring case, and is accepted for \
             keyword and instructor only. course-number-band lists every band whatever --limit \
             says.",
        ],
        positionals: &[PositionalSpec {
            name: "FIELD",
            kind: FILTER_OPTIONS_FIELDS,
            required: true,
            repeatable: false,
            description: "The filter whose values to list.",
        }],
        options: &[
            TERM_OPTION,
            CAMPUS_REQUIRED,
            option(
                "--query",
                Some("TEXT"),
                ValueKind::Text,
                "Keep the values that contain this text, ignoring case; for keyword and \
                 instructor only.",
            ),
            OptionSpec {
                default: Some("20"),
                min: Some("1"),
                max: Some("100"),
                ..option(
                    "--limit",
                    Some("N"),
                    ValueKind::Integer,
                    "The most values to return; moreAvailable says whether the instance has \
                     more.",
                )
            },
        ],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {field, items: [{value, label}], moreAvailable}, and truncated \
                 when --max-bytes left items out; moreAvailable is true when the instance has \
                 more values than --limit. Full: the instance's FilterOptionsResponseV2 \
                 unchanged.",
        maps_to: &["POST /api/v1/query/filter-options", STATUS_READ],
        examples: &[
            "RBCSP.exe filters options keyword --term current --campus NB --query calc",
            "RBCSP.exe filters options instructor --term 92026 --campus nb --query smith",
        ],
        error_codes: &[
            USAGE,
            NOT_RUNNING,
            START_FAILED,
            START_TIMEOUT,
            UNREACHABLE,
            EXITED,
            HOST_REFUSED,
            INVALID_FILTER,
            NOT_PULLED,
            NOT_READY,
            DISCOVERY,
            UNAVAILABLE,
            SERVER_FAILED,
            TOO_LARGE,
            MALFORMED,
            INTERNAL,
        ],
    },
    CommandSpec {
        id: CommandId::CoursesSearch,
        words: &["courses", "search"],
        phase: "P1",
        summary: "Search courses by filters, each with its section counts and a sample of \
                  sections with their open status.",
        description: &[
            "Sends the filters of the course search page. The values of one option are \
             alternatives, and every option given must hold. Without --campus the instance \
             searches every campus it offers for the term.",
            "Each course reports its sections: how many the instance returned for it, which \
             with section filters are the matching ones, how many of those are OPEN, CLOSED and \
             UNKNOWN, and the first --sections-per-course with their open status and their own \
             match. match is MATCH when the course or section meets every filter, or UNCERTAIN \
             when it stays in only because some of its data is not known, with those filters in \
             uncertainFilters.",
        ],
        positionals: &[],
        options: COURSE_SEARCH_OPTIONS,
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {page: {page, pageSize, total, totalPages}, items: [{course, \
                 code, title, credits, variants, sections: {total, byState: {OPEN, CLOSED, \
                 UNKNOWN}}, sample: [{section, sectionNumber, open, match, unknownFields}], \
                 match: {outcome, uncertainFilters}, unknownFields}]}, and truncated when \
                 --max-bytes left items out. A course is written TERM/CAMPUS/COURSE, a section \
                 TERM/CAMPUS/INDEX. credits is written in decimal as the browser page shows it, \
                 4 for the course data's 4_0 and 1.5 for 1_5, and a value of another form, such \
                 as BA, as the course data has it. Full: the instance's CourseQueryResponseV1 \
                 unchanged, with credits in the course data's form, such as 4_0.",
        maps_to: &["POST /api/v1/query/courses", STATUS_READ],
        examples: &[
            "RBCSP.exe courses search --term current --campus NB --keyword calculus",
            "RBCSP.exe courses search --term fall-2026 --subject 198 --open-status open",
        ],
        error_codes: SEARCH_ERRORS,
    },
    CommandSpec {
        id: CommandId::CoursesShow,
        words: &["courses", "show"],
        phase: "P1",
        summary: "Show one course: each variant with its title, credits, prerequisite and core \
                  codes, and each section with its meetings and open status.",
        description: &[
            "A course can have several variants, such as topics under one course code; each is \
             listed with its own sections. Sections are not filtered.",
        ],
        positionals: &[PositionalSpec {
            name: "KEY",
            kind: ValueKind::CourseKey,
            required: true,
            repeatable: false,
            description: "The course, written TERM/CAMPUS/COURSE such as 92026/NB/01:198:111; \
                          TERM takes every form --term takes and CAMPUS is read in upper case.",
        }],
        options: &[],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {course, code, variants: [{title, credits, level, prerequisite, \
                 coreCodes, sections: [{section, sectionNumber, instructors, modality, \
                 synchronicity, meetings, open, unknownFields}], unknownFields}]}. credits is \
                 written in decimal as the browser page shows it, 4 for the course data's 4_0 \
                 and 1.5 for 1_5, and a value of another form, such as BA, as the course data \
                 has it. Full: the instance's CourseDetailResponseV1 unchanged, with credits in \
                 the course data's form, such as 4_0. A course that does not exist: \
                 INVALID_COURSE_GROUP_KEY, exit 5.",
        maps_to: &["POST /api/v1/query/course-detail", STATUS_READ],
        examples: &[
            "RBCSP.exe courses show 92026/NB/01:198:111",
            "RBCSP.exe courses show current/NB/01:640:151 --view full --max-bytes 1048576",
        ],
        error_codes: &[
            USAGE,
            NOT_RUNNING,
            START_FAILED,
            START_TIMEOUT,
            UNREACHABLE,
            EXITED,
            HOST_REFUSED,
            INVALID_FILTER,
            NOT_PULLED,
            ErrorCode::Shared(ApiErrorCode::InvalidCourseGroupKey),
            NOT_READY,
            DISCOVERY,
            UNAVAILABLE,
            SERVER_FAILED,
            TOO_LARGE,
            MALFORMED,
            INTERNAL,
        ],
    },
    CommandSpec {
        id: CommandId::SectionsSearch,
        words: &["sections", "search"],
        phase: "P1",
        summary: "Search sections by filters, each with its course, meetings, instructors and \
                  open status.",
        description: &[
            "Sends the filters of the course search page and lists sections rather than \
             courses. The values of one option are alternatives, and every option given must \
             hold. Without --campus the instance searches every campus it offers for the term.",
            "match is MATCH when the section meets every filter, or UNCERTAIN when it stays in \
             only because some of its data is not known, with those filters in \
             uncertainFilters.",
        ],
        positionals: &[],
        options: SECTION_SEARCH_OPTIONS,
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {page: {page, pageSize, total, totalPages}, items: [{section, \
                 course, title, sectionNumber, credits, instructors, modality, synchronicity, \
                 meetings: [{days, start, end, kind, modality, campus, building, room, \
                 unknownFields}], open, match: {outcome, uncertainFilters}, unknownFields}]}, and \
                 truncated when --max-bytes left items out. credits is written in decimal as the \
                 browser page shows it, 4 for the course data's 4_0 and 1.5 for 1_5, and a value \
                 of another form, such as BA, as the course data has it. Full: the instance's \
                 SectionQueryResponseV1 unchanged, with credits in the course data's form, such \
                 as 4_0.",
        maps_to: &["POST /api/v1/query/sections", STATUS_READ],
        examples: &[
            "RBCSP.exe sections search --term current --subject 198 --open-status open",
            "RBCSP.exe sections search --term 92026 --available TUE@12:00-18:00",
        ],
        error_codes: SEARCH_ERRORS,
    },
    CommandSpec {
        id: CommandId::SectionsShow,
        words: &["sections", "show"],
        phase: "P1",
        summary: "Show one section: its course, meetings, instructors, notes, special \
                  permission and open status.",
        description: &[
            "permission gives the special permission codes and their descriptions for adding \
             and for dropping the section; a code means the section needs that permission.",
        ],
        positionals: &[PositionalSpec {
            name: "KEY",
            kind: ValueKind::SectionKey,
            required: true,
            repeatable: false,
            description: SECTION_KEY_TEXT,
        }],
        options: &[],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {section, course, title, sectionNumber, subtitle, credits, \
                 instructors, modality, synchronicity, meetings, examCode, sessionDates, notes, \
                 comments, permission: {addCode, addDescription, dropCode, dropDescription}, \
                 open, unknownFields}. credits is written in decimal as the browser page shows \
                 it, 4 for the course data's 4_0 and 1.5 for 1_5, and a value of another form, \
                 such as BA, as the course data has it. Full: the instance's \
                 SectionDetailResponseV1 unchanged, with credits in the course data's form, such \
                 as 4_0. A section that does not exist: SECTION_NOT_FOUND, exit 5.",
        maps_to: &["POST /api/v1/query/section-detail", STATUS_READ],
        examples: &[
            "RBCSP.exe sections show 92026/NB/09223",
            "RBCSP.exe sections show current/NB/09223 --view full",
        ],
        error_codes: &[
            USAGE,
            NOT_RUNNING,
            START_FAILED,
            START_TIMEOUT,
            UNREACHABLE,
            EXITED,
            HOST_REFUSED,
            INVALID_FILTER,
            NOT_PULLED,
            ErrorCode::Shared(ApiErrorCode::SectionNotFound),
            NOT_READY,
            DISCOVERY,
            UNAVAILABLE,
            SERVER_FAILED,
            TOO_LARGE,
            MALFORMED,
            INTERNAL,
        ],
    },
    CommandSpec {
        id: CommandId::OpenStatus,
        words: &["open", "status"],
        phase: "P1",
        summary: "Report whether sections have open seats, when that was observed and how \
                  fresh it is.",
        description: &[
            "Asks the instance's open-seat record of each term and campus, one request for each, \
             about the sections given. state is OPEN, CLOSED or UNKNOWN as the instance last \
             observed it; freshness is FRESH while that observation is within its freshness \
             window, STALE after it, and UNKNOWN without one; ageSeconds is the age of the \
             observation at meta.evaluatedAt.",
            "A key the course data does not contain is listed in notFound; when no key is \
             found the command ends with SECTIONS_NOT_FOUND, exit 5. Each answered request also \
             asks the instance to keep refreshing the term and campus for the next two minutes.",
            "Use RBCSP.exe watch wait to wait for a seat to open instead of polling open status.",
        ],
        positionals: &[PositionalSpec {
            name: "KEY",
            kind: ValueKind::SectionKey,
            required: true,
            repeatable: true,
            description: "Sections, each written TERM/CAMPUS/INDEX such as 92026/NB/09223; TERM \
                          takes every form --term takes and CAMPUS is read in upper case. A key \
                          given twice is asked once; more than 510 of one term and campus are \
                          asked in several requests.",
        }],
        options: &[],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Summary: data {sections: [{section, open: {state, observedAt, freshUntil, \
                 uncertainty, freshAtEvaluation, source: OPEN_STATUS, freshness, \
                 lastKnownGoodAgeSeconds, ageSeconds}, lastObservationId, unknownFields}], \
                 notFound, targets: [{target, freshness: {state, observedAt, freshUntil, \
                 lastKnownGoodAgeSeconds, uncertainty}, latestFailureAt, unknownFields}]}, \
                 sections in the order given, and truncated when --max-bytes left sections out. \
                 Full: an array of the instance's OpenBatchStatusV1, one for each request.",
        maps_to: &[
            "POST /api/v1/open/batch-status, once for each term and campus",
            "GET /api/v1/service/status first when a TERM is current or next, and after an \
             answer that the term, a campus or its data is not ready, to tell whether waiting can \
             help",
        ],
        examples: &[
            "RBCSP.exe open status 92026/NB/09223",
            "RBCSP.exe open status current/NB/09223 current/NB/09224 --pretty",
        ],
        error_codes: &[
            USAGE,
            NOT_RUNNING,
            START_FAILED,
            START_TIMEOUT,
            UNREACHABLE,
            EXITED,
            HOST_REFUSED,
            INVALID_FILTER,
            NOT_PULLED,
            NOT_READY,
            DISCOVERY,
            UNAVAILABLE,
            SERVER_FAILED,
            ErrorCode::Cli(CliErrorCode::SectionsNotFound),
            TOO_LARGE,
            MALFORMED,
            INTERNAL,
        ],
    },
    CommandSpec {
        id: CommandId::WatchList,
        words: &["watch", "list"],
        phase: "P2",
        summary: "List desired watches and their current physical state.",
        description: &[
            "A legacy instance can omit its audience count. watchConnections is then null, and the reason WATCH_CONNECTION_COUNT_UNKNOWN marks each unverified entry.",
        ],
        positionals: &[],
        options: &[INCLUDE_REMOVED],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Authority generation, read time, audience count and entries with state, reason and failure. Full includes each materialization stamp.",
        maps_to: &[
            "GET /api/v1/local/desired-watch",
            "GET /api/v1/local/instance",
        ],
        examples: &["RBCSP.exe watch list --include-removed"],
        error_codes: LOCAL_READ_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchAdd,
        words: &["watch", "add"],
        phase: "P2",
        summary: "Save a watch policy for one or more sections.",
        description: &[
            "Every section must belong to a watchable term. If any term is outside the watchable window, the command saves no changes.",
        ],
        positionals: &[KEYS],
        options: &[MODE, MAX_AUDIBLE, CONTINUOUS_DURATION],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Mutation outcome, changed rows and polling note.",
        maps_to: &[
            "GET /api/v1/service/status",
            "GET and PUT /api/v1/local/desired-watch",
            "PUT /api/v1/local/desired-watch/batch",
        ],
        examples: &["RBCSP.exe watch add current/NB/09223 --mode continuous"],
        error_codes: WATCH_ADD_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchRemove,
        words: &["watch", "remove"],
        phase: "P2",
        summary: "Remove desired watches using their current revisions.",
        description: &[],
        positionals: &[KEYS],
        options: &[],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Mutation outcome and changed flag for each section.",
        maps_to: &[
            "GET and PUT /api/v1/local/desired-watch",
            "PUT /api/v1/local/desired-watch/batch",
        ],
        examples: &["RBCSP.exe watch remove current/NB/09223"],
        error_codes: WATCH_REMOVE_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchWait,
        words: &["watch", "wait"],
        phase: "P2",
        summary: "Wait for fresh evidence that any requested section is open.",
        description: &[
            "On an older instance that omits its installation ID, use --no-add for a read-only wait.",
            "The initial status must be OPEN and FRESH within --max-age. Later OPEN observations must still be fresh when received. Coverage measures the time all requested sections had verified running stamps and a live connection.",
            "When the wait adds rows, it reserves up to 10 percent of its remaining timeout (at most 250 ms) for the final read and optional conditional deletion. desiredWatch reports unverified cleanup.",
        ],
        positionals: &[KEYS],
        options: &[STREAM, MAX_AGE, NO_ADD, REMOVE_ADDED, MAX_RECONNECTS],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "OPEN evidence or the reason the wait ended, last observations, coverage in seconds and the disposition of added watches. With --stream, compact JSON Lines ends with the result envelope.",
        maps_to: &[
            "GET /api/v1/service/status",
            "POST /api/v1/open/batch-status",
            "GET and PUT /api/v1/local/desired-watch",
            "PUT /api/v1/local/desired-watch/batch for several missing keys; commitRevision=original when cleanup is requested",
            "WebSocket /api/v1/watch",
        ],
        examples: &["RBCSP.exe watch wait current/NB/09223 --timeout 90s --remove-added"],
        error_codes: WATCH_WAIT_ERRORS,
    },
    CommandSpec {
        id: CommandId::TermsPull,
        words: &["terms", "pull"],
        phase: "P3",
        summary: "Request course data for a manual term in the local window.",
        description: &[],
        positionals: &[TERM_POS],
        options: &[],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Term, disposition and targetCount. Full includes the response contract version.",
        maps_to: &["POST /api/v1/local/terms/pull"],
        examples: &["RBCSP.exe terms pull summer-2026"],
        error_codes: &[
            ErrorCode::Cli(CliErrorCode::PackageUnverified),
            ErrorCode::Local(LocalApiErrorCode::InternalError),
            USAGE,
            NOT_RUNNING,
            START_FAILED,
            START_TIMEOUT,
            UNREACHABLE,
            EXITED,
            MALFORMED,
            INTERNAL,
            TOO_LARGE,
            ErrorCode::Local(LocalApiErrorCode::TermOutOfRange),
            ErrorCode::Local(LocalApiErrorCode::TermNotPublished),
            ErrorCode::Local(LocalApiErrorCode::StorageBusy),
        ],
    },
    CommandSpec {
        id: CommandId::History,
        words: &["history"],
        phase: "P3",
        summary: "Read the first page of episode history.",
        description: &[],
        positionals: &[],
        options: &[],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Episode summaries, total, limit and offset. Full includes all stored episode fields.",
        maps_to: &["GET /api/v1/local/history"],
        examples: &["RBCSP.exe history"],
        error_codes: LOCAL_READ_ERRORS,
    },
    CommandSpec {
        id: CommandId::FiltersValidate,
        words: &["filters", "validate"],
        phase: "P3",
        summary: "Validate dynamic filters for a course search.",
        description: &[],
        positionals: &[],
        options: VALIDATION_OPTIONS,
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "The validation result, including rejected dynamic values.",
        maps_to: &["POST /api/v1/query/validate-dynamic-filters"],
        examples: &["RBCSP.exe filters validate --term current --campus NB --subject 198"],
        error_codes: SEARCH_ERRORS,
    },
    CommandSpec {
        id: CommandId::FiltersSchema,
        words: &["filters", "schema"],
        phase: "P3",
        summary: "Read the definitions of the 18 query filter fields.",
        description: &[],
        positionals: &[],
        options: &[],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "The filter schema returned by the instance.",
        maps_to: &["GET /api/v1/query/filter-schema"],
        examples: &["RBCSP.exe filters schema"],
        error_codes: SEARCH_ERRORS,
    },
    CommandSpec {
        id: CommandId::OpenTarget,
        words: &["open", "target"],
        phase: "P3",
        summary: "Read refresh, scheduler, breaker and freshness data for one target.",
        description: &[],
        positionals: &[],
        options: &[TERM_OPTION, ONE_CAMPUS],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "The OpenRefreshStatusV1 for the term and campus.",
        maps_to: &["POST /api/v1/open/status"],
        examples: &["RBCSP.exe open target --term current --campus NB"],
        error_codes: SEARCH_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchEvents,
        words: &["watch", "events"],
        phase: "P3",
        summary: "Stream watch events until the deadline.",
        description: &[],
        positionals: &[],
        options: &[SECTIONS, MAX_RECONNECTS],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::JsonLines,
        output: "One compact JSON line per event, followed by the result envelope with counts and reconnects.",
        maps_to: &["WebSocket /api/v1/watch"],
        examples: &["RBCSP.exe watch events --section current/NB/09223 --timeout 30s"],
        error_codes: WATCH_EVENT_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchAck,
        words: &["watch", "ack"],
        phase: "P3",
        summary: "Acknowledge a continuous episode or all active episodes.",
        description: &[],
        positionals: &[OPTIONAL_KEY],
        options: &[ALL_EPISODES, EPISODE, WATCH_ID],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Private receipt and events produced by this command.",
        maps_to: &["GET /api/v1/local/desired-watch", "WebSocket /api/v1/watch"],
        examples: &["RBCSP.exe watch ack --all"],
        error_codes: WATCH_CONTROL_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchDismiss,
        words: &["watch", "dismiss"],
        phase: "P3",
        summary: "Dismiss a specific alert.",
        description: &[],
        positionals: &[KEY],
        options: &[ALERT, REQUIRED_EPISODE, WATCH_ID],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Private receipt and events produced by this command.",
        maps_to: &["GET /api/v1/local/desired-watch", "WebSocket /api/v1/watch"],
        examples: &[
            "RBCSP.exe watch dismiss current/NB/09223 --episode 12345678-1234-4123-8123-123456789abc --alert 22345678-1234-4123-8123-123456789abc",
        ],
        error_codes: WATCH_CONTROL_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchResume,
        words: &["watch", "resume"],
        phase: "P3",
        summary: "Resume a timed-out continuous episode.",
        description: &[],
        positionals: &[KEY],
        options: &[REQUIRED_EPISODE, WATCH_ID],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Private receipt and events produced by this command.",
        maps_to: &["GET /api/v1/local/desired-watch", "WebSocket /api/v1/watch"],
        examples: &[
            "RBCSP.exe watch resume current/NB/09223 --episode 12345678-1234-4123-8123-123456789abc",
        ],
        error_codes: WATCH_CONTROL_ERRORS,
    },
    CommandSpec {
        id: CommandId::WatchResetAudible,
        words: &["watch", "reset-audible"],
        phase: "P3",
        summary: "Reset the audible count of an active watch.",
        description: &[],
        positionals: &[KEY],
        options: &[WATCH_ID],
        global_options: LIST_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Private receipt and events produced by this command.",
        maps_to: &["GET /api/v1/local/desired-watch", "WebSocket /api/v1/watch"],
        examples: &["RBCSP.exe watch reset-audible current/NB/09223"],
        error_codes: WATCH_CONTROL_ERRORS,
    },
    CommandSpec {
        id: CommandId::SettingsGet,
        words: &["settings", "get"],
        phase: "P3",
        summary: "Read local settings.",
        description: &[],
        positionals: &[],
        options: &[],
        global_options: QUERY_OPTIONS,
        output_format: OutputFormat::Json,
        output: "Current settings including refresh intervals and sound policy. Full includes the stored revision.",
        maps_to: &["GET /api/v1/local/settings"],
        examples: &["RBCSP.exe settings get"],
        error_codes: LOCAL_READ_ERRORS,
    },
];
