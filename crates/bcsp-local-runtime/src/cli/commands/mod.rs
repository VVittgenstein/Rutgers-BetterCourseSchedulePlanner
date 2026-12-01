//! One module per noun; [`run`] picks the command the command line named.

mod catalog;
mod courses;
mod describe;
mod filters;
mod help;
mod instance;
mod open;
mod query;
mod sections;
mod serve;
mod service;
mod version;

#[cfg(test)]
mod requests;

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
        CommandId::OpenStatus => Outcome::Document(open::status(invocation, progress)),
    }
}
