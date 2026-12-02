//! Rutgers term windows shared by the local and public products.

#![forbid(unsafe_code)]
#![deny(warnings)]

mod term_window;

pub use term_window::{
    RUTGERS_CALENDAR_SOURCES, RUTGERS_TERM_CALENDAR_DIAGNOSTIC_CODE, RUTGERS_TERM_CALENDAR_VERSION,
    RUTGERS_TIME_ZONE, RutgersCalendarSource, RutgersTermSeason, RutgersTermWindow,
    RutgersTermWindowError, RutgersTermWindowScope, RutgersVisibleTerm,
};
