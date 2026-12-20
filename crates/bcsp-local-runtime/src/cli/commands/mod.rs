//! One module per noun; [`run`] picks the command the command line named.

mod catalog;
mod courses;
mod describe;
mod diagnostics;
mod filters;
mod help;
mod instance;
mod open;
mod query;
mod sections;
mod serve;
mod service;
mod version;
mod watch;
mod watch_wait;

#[cfg(test)]
mod requests;
#[cfg(test)]
pub(super) use query::tests::status as test_service_status;

use super::Invocation;
use super::Progress;
use super::output::{ExitStatus, Response};
use super::spec::CommandId;

/// What a command leaves to be written.
pub(crate) enum Outcome {
    /// One JSON document.
    Document(Response),
    /// Text, for `help`.
    Text(String),
    /// Nothing more to write: `serve` ran to its end.
    Exit(ExitStatus),
}

pub(crate) fn run(invocation: &Invocation<'_>, progress: &mut Progress<'_>) -> Outcome {
    match invocation.args.spec().id {
        CommandId::Help => help::run(invocation),
        CommandId::Describe => Outcome::Document(describe::run()),
        CommandId::Version => Outcome::Document(version::run()),
        CommandId::InstanceStatus => Outcome::Document(instance::status(invocation, progress)),
        CommandId::InstanceStart => Outcome::Document(instance::start(invocation, progress)),
        CommandId::InstanceStop => Outcome::Document(instance::stop(invocation, progress)),
        CommandId::Serve => serve::run(invocation, progress),
        CommandId::ServiceStatus => Outcome::Document(service::status(invocation, progress)),
        CommandId::CatalogSubjects => Outcome::Document(catalog::subjects(invocation, progress)),
        CommandId::CatalogCoreCodes => Outcome::Document(catalog::core_codes(invocation, progress)),
        CommandId::FiltersOptions => Outcome::Document(filters::options(invocation, progress)),
        CommandId::CoursesSearch => Outcome::Document(courses::search(invocation, progress)),
        CommandId::CoursesShow => Outcome::Document(courses::show(invocation, progress)),
        CommandId::SectionsSearch => Outcome::Document(sections::search(invocation, progress)),
        CommandId::SectionsShow => Outcome::Document(sections::show(invocation, progress)),
        CommandId::TermsPull
        | CommandId::History
        | CommandId::SettingsGet
        | CommandId::FiltersSchema
        | CommandId::FiltersValidate
        | CommandId::OpenTarget => Outcome::Document(diagnostics::run(invocation, progress)),
        CommandId::WatchList | CommandId::WatchAdd | CommandId::WatchRemove => {
            Outcome::Document(watch::run(invocation, progress))
        }
        CommandId::WatchWait
        | CommandId::WatchEvents
        | CommandId::WatchAck
        | CommandId::WatchDismiss
        | CommandId::WatchResume
        | CommandId::WatchResetAudible => Outcome::Document(watch_wait::run(invocation, progress)),
        CommandId::OpenStatus => Outcome::Document(open::status(invocation, progress)),
    }
}
