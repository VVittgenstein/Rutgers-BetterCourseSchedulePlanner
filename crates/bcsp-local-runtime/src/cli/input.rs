//! The forms a caller writes terms, campuses, keys, credit ranges and
//! availability windows in, read into the contract's own types.
//!
//! Every value is checked by the contract type it becomes, so a command line
//! the instance would refuse is refused here first, with exit 2 and nothing
//! sent.

use std::fmt;

use bcsp_contracts::{
    AvailabilityWindowV1, CampusCode, CourseGroupKey, CourseString, CreditRangeV1, SectionIndex,
    SectionKey, TermId, WeekdayV1,
};
use bcsp_domain::RutgersTermSeason;

/// The seasons a term can be named by, with their Rutgers season codes.
const SEASONS: &[(&str, RutgersTermSeason)] = &[
    ("winter", RutgersTermSeason::Winter),
    ("spring", RutgersTermSeason::Spring),
    ("summer", RutgersTermSeason::Summer),
    ("fall", RutgersTermSeason::Fall),
];

/// The largest number of whole credits a range bound may name.
const MAX_WHOLE_CREDITS: u32 = 1_000;

/// A term as typed: an ID, or one the instance's term window names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TermArg {
    Id(TermId),
    /// The window's current term.
    Current,
    /// The window's next term.
    Next,
}

impl fmt::Display for TermArg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(term) => formatter.write_str(term.as_str()),
            Self::Current => formatter.write_str("current"),
            Self::Next => formatter.write_str("next"),
        }
    }
}

/// `TERM/CAMPUS/INDEX` as typed, before `current` or `next` is resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SectionKeyArg {
    pub(crate) term: TermArg,
    pub(crate) campus: CampusCode,
    pub(crate) index: SectionIndex,
}

impl SectionKeyArg {
    pub(crate) fn key(&self, term: TermId) -> SectionKey {
        SectionKey::new(term, self.campus.clone(), self.index.clone())
    }
}

/// `TERM/CAMPUS/COURSE` as typed, before `current` or `next` is resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CourseKeyArg {
    pub(crate) term: TermArg,
    pub(crate) campus: CampusCode,
    pub(crate) course: CourseString,
}

impl CourseKeyArg {
    pub(crate) fn key(&self, term: TermId) -> CourseGroupKey {
        CourseGroupKey::new(term, self.campus.clone(), self.course.clone())
    }
}

const TERM_FORMS: &str =
    "write a term ID such as 92026, current, next, or a season and year such as fall-2026";

/// Reads TERM in one of three forms: `current` or `next` (any case); a
/// season and a four-digit year such as `fall-2026` (any case), which
/// becomes the season code and the year; or a Rutgers term ID, a season
/// code (0, 1, 7 or 9) and a four-digit year such as `92026`.
pub(crate) fn term(text: &str) -> Result<TermArg, String> {
    if text.eq_ignore_ascii_case("current") {
        return Ok(TermArg::Current);
    }
    if text.eq_ignore_ascii_case("next") {
        return Ok(TermArg::Next);
    }
    if let Some((season, year)) = text.split_once('-')
        && let Some((_, season)) = SEASONS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(season))
    {
        if year.len() != 4 || !year.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "the year of {text} must have four digits, such as fall-2026"
            ));
        }
        return TermId::try_from(format!("{}{year}", season.term_code()))
            .map(TermArg::Id)
            .map_err(|error| error.to_string());
    }
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        let season = SEASONS
            .iter()
            .any(|(_, season)| text.starts_with(char::from(b'0' + season.term_code())));
        if text.len() != 5 || !season {
            return Err(format!(
                "a term ID is a season code (0 winter, 1 spring, 7 summer, 9 fall) and a \
                 four-digit year, such as 92026; {TERM_FORMS}"
            ));
        }
        return TermId::try_from(text)
            .map(TermArg::Id)
            .map_err(|_| TERM_FORMS.to_owned());
    }
    Err(TERM_FORMS.to_owned())
}

/// Reads CAMPUS in upper case: `nb` is `NB`.
pub(crate) fn campus(text: &str) -> Result<CampusCode, String> {
    CampusCode::try_from(text.to_ascii_uppercase()).map_err(|_| {
        "write a campus code of letters, digits and _, such as NB, NK or CM".to_owned()
    })
}

/// Splits `TERM/CAMPUS/LAST` into its three parts.
fn three_parts<'a>(text: &'a str, last: &str) -> Result<(TermArg, CampusCode, &'a str), String> {
    let parts: Vec<&str> = text.split('/').collect();
    let [term_text, campus_text, rest] = parts.as_slice() else {
        return Err(format!(
            "write TERM/CAMPUS/{last} with two slashes, such as 92026/NB/{}",
            if last == "INDEX" {
                "09223"
            } else {
                "01:198:111"
            }
        ));
    };
    Ok((term(term_text)?, campus(campus_text)?, rest))
}

/// Reads a section key, `TERM/CAMPUS/INDEX` such as `92026/NB/09223`.
pub(crate) fn section_key(text: &str) -> Result<SectionKeyArg, String> {
    let (term, campus, index) = three_parts(text, "INDEX")?;
    let index = SectionIndex::try_from(index)
        .map_err(|_| format!("the index {index:?} must be five digits, such as 09223"))?;
    Ok(SectionKeyArg {
        term,
        campus,
        index,
    })
}

/// Reads a course key, `TERM/CAMPUS/COURSE` such as `92026/NB/01:198:111`.
pub(crate) fn course_key(text: &str) -> Result<CourseKeyArg, String> {
    let (term, campus, course) = three_parts(text, "COURSE")?;
    let course = CourseString::try_from(course).map_err(|_| {
        format!(
            "the course {course:?} must be a course code of letters, digits, :, ., _ and -, \
             such as 01:198:111"
        )
    })?;
    Ok(CourseKeyArg {
        term,
        campus,
        course,
    })
}

/// Reads `MIN..MAX`, `..MAX` or `MIN..` in credits, such as `3..4` or
/// `1.5..`, as hundredths of a credit.
pub(crate) fn credits(text: &str) -> Result<CreditRangeV1, String> {
    let Some((minimum, maximum)) = text.split_once("..") else {
        return Err("write MIN..MAX, ..MAX or MIN.., such as 3..4".to_owned());
    };
    let bound = |part: &str| -> Result<Option<u32>, String> {
        if part.is_empty() {
            Ok(None)
        } else {
            hundredths(part).map(Some)
        }
    };
    CreditRangeV1::try_new(bound(minimum)?, bound(maximum)?).map_err(|error| error.to_string())
}

/// `3` is 300 and `1.5` is 150 hundredths of a credit.
fn hundredths(text: &str) -> Result<u32, String> {
    let refused = || {
        format!(
            "{text:?} is not a number of credits: write a whole number with at most two \
             decimals, such as 3 or 1.5"
        )
    };
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || whole.len() > 4
        || fraction.len() > 2
        || (text.contains('.') && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(refused());
    }
    let whole: u32 = whole.parse().map_err(|_| refused())?;
    if whole > MAX_WHOLE_CREDITS {
        return Err(refused());
    }
    let fraction: u32 = format!("{fraction:0<2}").parse().map_err(|_| refused())?;
    Ok(whole * 100 + fraction)
}

/// The days an availability window names, in the three-letter and the full
/// spelling, with the weekday each one is.
const DAYS: &[(&str, &str, WeekdayV1)] = &[
    ("MON", "MONDAY", WeekdayV1::Monday),
    ("TUE", "TUESDAY", WeekdayV1::Tuesday),
    ("WED", "WEDNESDAY", WeekdayV1::Wednesday),
    ("THU", "THURSDAY", WeekdayV1::Thursday),
    ("FRI", "FRIDAY", WeekdayV1::Friday),
    ("SAT", "SATURDAY", WeekdayV1::Saturday),
    ("SUN", "SUNDAY", WeekdayV1::Sunday),
];

/// Reads `DAY@HH:MM-HH:MM` such as `TUE@12:00-18:00`: a day, MON to SUN or
/// MONDAY to SUNDAY in any case, and a start before an end on that day,
/// where the end may be 24:00.
pub(crate) fn window(text: &str) -> Result<AvailabilityWindowV1, String> {
    let refused = || {
        format!(
            "{text:?} is not a time window: write DAY@HH:MM-HH:MM such as TUE@12:00-18:00, \
             DAY being MON to SUN"
        )
    };
    let (day, times) = text.split_once('@').ok_or_else(refused)?;
    let weekday = DAYS
        .iter()
        .find(|(short, long, _)| day.eq_ignore_ascii_case(short) || day.eq_ignore_ascii_case(long))
        .map(|(_, _, weekday)| *weekday)
        .ok_or_else(refused)?;
    let (start, end) = times.split_once('-').ok_or_else(refused)?;
    let start = minute_of_day(start).ok_or_else(refused)?;
    let end = minute_of_day(end).ok_or_else(refused)?;
    AvailabilityWindowV1::try_new(weekday, start, end)
        .map_err(|_| format!("{text:?} must start before it ends, at 24:00 at the latest"))
}

/// `9:30` or `09:30` is minute 570 of the day; `24:00` is 1440.
fn minute_of_day(text: &str) -> Option<u16> {
    let (hours, minutes) = text.split_once(':')?;
    if hours.is_empty()
        || hours.len() > 2
        || minutes.len() != 2
        || !hours
            .bytes()
            .chain(minutes.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hours: u16 = hours.parse().ok()?;
    let minutes: u16 = minutes.parse().ok()?;
    if minutes > 59 || hours > 24 || (hours == 24 && minutes > 0) {
        return None;
    }
    Some(hours * 60 + minutes)
}

/// A term ID as a season and year, such as `Fall 2026` for `92026`; `None`
/// for an ID that is not a season code followed by a four-digit year.
pub(crate) fn term_label(term: &TermId) -> Option<String> {
    let text = term.as_str();
    let (code, year) = text.split_at_checked(1)?;
    if year.len() != 4 || !year.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let (name, _) = SEASONS
        .iter()
        .find(|(_, season)| code == char::from(b'0' + season.term_code()).to_string())?;
    let mut label = name[..1].to_ascii_uppercase();
    label.push_str(&name[1..]);
    Some(format!("{label} {year}"))
}

/// A Rutgers meeting day code as the three letters a window takes: `M` is
/// `MON`, `TH` and `H` are `THU`, `U` is `SUN`. `None` for any other code.
pub(crate) fn day_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "M" => "MON",
        "T" => "TUE",
        "W" => "WED",
        "H" | "TH" => "THU",
        "F" => "FRI",
        "S" => "SAT",
        "U" => "SUN",
        _ => return None,
    })
}

/// `570` is `09:30`.
pub(crate) fn clock(minute_of_day: u16) -> String {
    format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> TermArg {
        TermArg::Id(TermId::try_from(text).unwrap())
    }

    #[test]
    fn a_term_is_an_id_a_window_name_or_a_season_and_year() {
        for (typed, read) in [
            ("92026", id("92026")),
            ("02027", id("02027")),
            ("current", TermArg::Current),
            ("CURRENT", TermArg::Current),
            ("Next", TermArg::Next),
            ("fall-2026", id("92026")),
            ("FALL-2026", id("92026")),
            ("winter-2027", id("02027")),
            ("Spring-2027", id("12027")),
            ("summer-2026", id("72026")),
        ] {
            assert_eq!(term(typed), Ok(read), "{typed}");
        }
        for refused in [
            "",
            "9202",
            "920260",
            "32026",
            "fall-26",
            "fall-20266",
            "autumn-2026",
            "AUTUMN-2026",
            "fall2026",
            "FALL2026",
            "SPRING_2027",
            "92026/NB",
            // Term IDs the contract allows in other forms are not one of
            // the three a caller writes.
            "T2026F",
            "t2026f",
            "fall-",
        ] {
            assert!(term(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn a_campus_is_read_in_upper_case() {
        assert_eq!(campus("nb").unwrap().as_str(), "NB");
        assert_eq!(campus("Cm").unwrap().as_str(), "CM");
        assert_eq!(campus("campus_a").unwrap().as_str(), "CAMPUS_A");
        for refused in ["", "N B", "NB/", "nb-1"] {
            assert!(campus(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn keys_have_three_parts_and_take_every_term_form() {
        let key = section_key("92026/nb/09223").unwrap();
        assert_eq!(key.term, id("92026"));
        assert_eq!(key.campus.as_str(), "NB");
        assert_eq!(key.index.as_str(), "09223");
        assert_eq!(
            key.key(TermId::try_from("92026").unwrap()).to_string(),
            "92026/NB/09223"
        );
        assert_eq!(
            section_key("current/NB/09223").unwrap().term,
            TermArg::Current
        );
        assert_eq!(section_key("fall-2026/NB/09223").unwrap().term, id("92026"));
        for refused in [
            "92026/NB",
            "92026/NB/9223",
            "92026/NB/09223/1",
            "92026//09223",
            "9202/NB/09223",
            "92026/NB/0922a",
        ] {
            assert!(section_key(refused).is_err(), "{refused:?}");
        }

        // A course code holds colons, never a slash.
        let course = course_key("92026/nb/01:198:111").unwrap();
        assert_eq!(course.course.as_str(), "01:198:111");
        assert_eq!(course.campus.as_str(), "NB");
        let group = course.key(TermId::try_from("92026").unwrap());
        assert_eq!(group.course_string().as_str(), "01:198:111");
        assert_eq!(
            course_key("next/CM/50:198:111").unwrap().term,
            TermArg::Next
        );
        for refused in ["92026/NB/01:198/111", "92026/NB/", "92026/NB/01 198"] {
            assert!(course_key(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn credits_are_a_range_in_hundredths() {
        let range = |text: &str| {
            credits(text).map(|range| (range.minimum_hundredths(), range.maximum_hundredths()))
        };
        assert_eq!(range("3..4"), Ok((Some(300), Some(400))));
        assert_eq!(range("..3"), Ok((None, Some(300))));
        assert_eq!(range("3.."), Ok((Some(300), None)));
        assert_eq!(range("1.5..1.75"), Ok((Some(150), Some(175))));
        assert_eq!(range("0..0"), Ok((Some(0), Some(0))));
        assert_eq!(range("1.5.."), Ok((Some(150), None)));
        for refused in [
            "", "3", "..", "4..3", "a..4", "1.234..2", "3...4", "-1..2", "1...", "3...", "1001..",
        ] {
            assert!(credits(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn a_window_is_a_day_and_a_span_of_minutes() {
        let window_of = |text: &str| {
            window(text)
                .map(|window| (window.weekday(), window.start_minute(), window.end_minute()))
        };
        assert_eq!(
            window_of("TUE@12:00-18:00"),
            Ok((WeekdayV1::Tuesday, 720, 1_080))
        );
        assert_eq!(
            window_of("mon@9:00-9:30"),
            Ok((WeekdayV1::Monday, 540, 570))
        );
        assert_eq!(
            window_of("Sunday@00:00-24:00"),
            Ok((WeekdayV1::Sunday, 0, 1_440))
        );
        for refused in [
            "TUE 12:00-18:00",
            "TUE@12-18",
            "TUE@18:00-12:00",
            "TUE@12:00-12:00",
            "TUE@24:30-25:00",
            "TUE@12:60-13:00",
            "XYZ@12:00-13:00",
            "TUE@12:00",
            "TUE@123:00-124:00",
        ] {
            assert!(window(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn a_term_reads_as_its_season_and_year() {
        let label = |text: &str| term_label(&TermId::try_from(text).unwrap());
        assert_eq!(label("92026").as_deref(), Some("Fall 2026"));
        assert_eq!(label("02027").as_deref(), Some("Winter 2027"));
        assert_eq!(label("12027").as_deref(), Some("Spring 2027"));
        assert_eq!(label("72026").as_deref(), Some("Summer 2026"));
        assert_eq!(label("32026"), None);
        assert_eq!(label("T2026F"), None);
        assert_eq!(label("9202"), None);
    }

    #[test]
    fn meeting_days_and_minutes_read_as_a_window_writes_them() {
        assert_eq!(day_name("M"), Some("MON"));
        assert_eq!(day_name("TH"), Some("THU"));
        assert_eq!(day_name("H"), Some("THU"));
        assert_eq!(day_name("U"), Some("SUN"));
        assert_eq!(day_name("X"), None);
        assert_eq!(clock(570), "09:30");
        assert_eq!(clock(1_440), "24:00");
    }
}
