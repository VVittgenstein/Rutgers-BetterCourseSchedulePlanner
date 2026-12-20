//! Arena-packed prepared target dictionary shared across EagerWindow and
//! RequestedTerm serving paths.
//!
//! Plan entries borrow spellings directly from the normalized Catalog and the
//! preallocated FTS vocabulary slice so deduplication, case folding, and
//! longest-label selection reserve exact capacity before allocating text.
use super::*;
use crate::query_service::known_value;
use std::cmp::{Ordering as Cmp, Ordering::Equal};

const KEYWORD_DISPLAY_FTS: u8 = 1 << 0;
const KEYWORD_DISPLAY_IDENTIFIER: u8 = 1 << 1;

/// Contiguous UTF-8 arena with `u32` byte offsets (`offsets.len() == len + 1` when non-empty).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct CompactStrList {
    data: Box<[u8]>,
    offsets: Box<[u32]>,
}

impl CompactStrList {
    pub(super) fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn data_len(&self) -> usize {
        self.data.len()
    }

    pub(super) fn get(&self, index: usize) -> Option<&str> {
        let start = *self.offsets.get(index)? as usize;
        let end = *self.offsets.get(index + 1)? as usize;
        std::str::from_utf8(&self.data[start..end]).ok()
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        (0..self.len()).map(|index| self.get(index).expect("validated UTF-8 slice"))
    }

    pub(super) fn heap_bytes(&self) -> u64 {
        (self.data.len() as u64)
            .saturating_add((self.offsets.len() as u64).saturating_mul(size_of::<u32>() as u64))
    }
}

pub(super) struct CompactStrListBuilder {
    data: Vec<u8>,
    offsets: Vec<u32>,
}

impl CompactStrListBuilder {
    pub(super) fn with_capacity(count: usize, total_bytes: usize) -> Self {
        if count == 0 {
            Self {
                data: Vec::new(),
                offsets: Vec::new(),
            }
        } else {
            let mut offsets = Vec::with_capacity(count + 1);
            offsets.push(0);
            Self {
                data: Vec::with_capacity(total_bytes),
                offsets,
            }
        }
    }

    pub(super) fn push(&mut self, value: &str) -> Result<(), PreparedServingError> {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        self.data.extend_from_slice(value.as_bytes());
        let end = u32::try_from(self.data.len())
            .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
        self.offsets.push(end);
        Ok(())
    }

    pub(super) fn finish(self) -> CompactStrList {
        if self.offsets.len() <= 1 {
            CompactStrList::default()
        } else {
            CompactStrList {
                data: self.data.into_boxed_slice(),
                offsets: self.offsets.into_boxed_slice(),
            }
        }
    }
}

/// Sorted, deduplicated string set backed by a [`CompactStrList`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct CompactStrSet(pub(super) CompactStrList);

impl CompactStrSet {
    #[cfg(test)]
    pub(super) fn from_iter_str<'a>(
        values: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, PreparedServingError> {
        let unique: BTreeSet<&'a str> = values.into_iter().collect();
        let total_bytes = unique.iter().map(|s| s.len()).sum();
        let mut builder = CompactStrListBuilder::with_capacity(unique.len(), total_bytes);
        for value in unique {
            builder.push(value)?;
        }
        Ok(Self(builder.finish()))
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn data_len(&self) -> usize {
        self.0.data_len()
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        self.0.iter()
    }

    pub(super) fn heap_bytes(&self) -> u64 {
        self.0.heap_bytes()
    }

    pub(super) fn contains(&self, target: &str) -> bool {
        let len = self.0.len();
        if len == 0 {
            return false;
        }
        let needle = target.as_bytes();
        let mut low = 0usize;
        let mut high = len;
        while low < high {
            let mid = low + (high - low) / 2;
            let start = self.0.offsets[mid] as usize;
            let end = self.0.offsets[mid + 1] as usize;
            match self.0.data[start..end].cmp(needle) {
                Cmp::Less => low = mid + 1,
                Cmp::Greater => high = mid,
                Cmp::Equal => return true,
            }
        }
        false
    }
}

/// Unified keyword arena retaining every distinct raw spelling once in
/// `(ascii_fold(s), s)` order so ASCII-only `CourseText` validation binary-searches
/// `spellings` directly while Unicode-grouped display winners carry 1-byte source
/// flags and sparse `(value_slot, label_slot)` overrides.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct CompactKeywords {
    spellings: CompactStrList,
    flags: Box<[u8]>,
    label_overrides: Box<[(u32, u32)]>,
}

impl CompactKeywords {
    fn len(&self) -> usize {
        self.spellings.len()
    }

    fn value(&self, index: usize) -> &str {
        self.spellings.get(index).expect("valid keyword index")
    }

    fn label(&self, index: usize) -> &str {
        if self.label_overrides.is_empty() {
            return self.value(index);
        }
        let slot = u32::try_from(index).unwrap_or(u32::MAX);
        match self
            .label_overrides
            .binary_search_by_key(&slot, |&(val_slot, _)| val_slot)
        {
            Ok(pos) => self.value(self.label_overrides[pos].1 as usize),
            Err(_) => self.value(index),
        }
    }

    fn contains_ascii_lower(&self, normalized: &str) -> bool {
        let len = self.len();
        if len == 0 {
            return false;
        }
        let needle = normalized.bytes();
        let mut low = 0usize;
        let mut high = len;
        while low < high {
            let mid = low + (high - low) / 2;
            match ascii_fold(self.value(mid)).cmp(needle.clone()) {
                Cmp::Less => low = mid + 1,
                Cmp::Greater => high = mid,
                Cmp::Equal => return true,
            }
        }
        false
    }

    fn heap_bytes(&self) -> u64 {
        self.spellings
            .heap_bytes()
            .saturating_add(self.flags.len() as u64)
            .saturating_add(
                (self.label_overrides.len() as u64).saturating_mul(size_of::<(u32, u32)>() as u64),
            )
    }
}

/// Arena-packed option list ordered by Unicode-lowercased `value`, serving both
/// filter-options enumeration and zero-allocation dynamic filter validation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct CompactOptionSet {
    values: CompactStrList,
    label_overrides: Box<[(u32, Box<str>)]>,
}

impl CompactOptionSet {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn value(&self, index: usize) -> &str {
        self.values.get(index).expect("valid option index")
    }

    fn label(&self, index: usize) -> &str {
        if self.label_overrides.is_empty() {
            return self.value(index);
        }
        let slot = u32::try_from(index).unwrap_or(u32::MAX);
        match self
            .label_overrides
            .binary_search_by_key(&slot, |&(entry_slot, _)| entry_slot)
        {
            Ok(pos) => &self.label_overrides[pos].1,
            Err(_) => self.value(index),
        }
    }

    fn contains_lowercase(&self, normalized_lower: &str) -> bool {
        let len = self.len();
        if len == 0 {
            return false;
        }
        let mut low = 0usize;
        let mut high = len;
        while low < high {
            let mid = low + (high - low) / 2;
            let candidate = self.value(mid);
            let ordering = if candidate.is_ascii() {
                ascii_fold(candidate).cmp(normalized_lower.bytes())
            } else {
                Text::Plain(candidate)
                    .chars(Case::Lower)
                    .cmp(normalized_lower.chars())
            };
            match ordering {
                Cmp::Less => low = mid + 1,
                Cmp::Greater => high = mid,
                Cmp::Equal => return true,
            }
        }
        false
    }

    fn heap_bytes(&self) -> u64 {
        let overrides_struct =
            (self.label_overrides.len() as u64).saturating_mul(size_of::<(u32, Box<str>)>() as u64);
        let overrides_text = self
            .label_overrides
            .iter()
            .map(|(_, label)| label.len() as u64)
            .sum::<u64>();
        self.values
            .heap_bytes()
            .saturating_add(overrides_struct)
            .saturating_add(overrides_text)
    }
}

#[derive(Clone, Copy)]
enum Input<'a> {
    Keyword(&'a str),
    Level(&'a str),
    Instructor(&'a str),
    Location(&'a bcsp_contracts::NormalizedOccurrenceV1),
    Exam(&'a bcsp_contracts::NormalizedSectionV1),
    Subject(&'a str),
    Core(&'a str),
}

enum Text<'a> {
    Plain(&'a str),
    Upper(&'a str),
    Words(&'a str),
    CodeLabel(&'a str, &'a str),
}

#[derive(Clone, Copy)]
enum Case {
    Display,
    Lower,
    AsciiUpper,
}

impl<'a> Input<'a> {
    fn text(self, label: bool) -> Text<'a> {
        let pair = |code: Option<&'a String>, desc: Option<&'a String>| {
            let code = code.map(|v| v.trim()).filter(|v| !v.is_empty());
            let desc = desc.map(|v| v.trim()).filter(|v| !v.is_empty());
            match (code, desc, label) {
                (Some(c), Some(d), true) => Text::CodeLabel(c, d),
                (Some(c), _, _) => Text::Upper(c),
                (None, Some(d), true) => Text::Plain(d),
                (None, Some(d), false) => Text::Upper(d),
                _ => Text::Plain(""),
            }
        };
        match self {
            Self::Keyword(s) | Self::Subject(s) | Self::Core(s) => Text::Plain(s),
            Self::Level(s) if label && s.eq_ignore_ascii_case("U") => {
                Text::Plain("U · Undergraduate")
            }
            Self::Level(s) if label && s.eq_ignore_ascii_case("G") => Text::Plain("G · Graduate"),
            Self::Level(s) => Text::Upper(s),
            Self::Instructor(s) => Text::Words(s),
            Self::Location(o) => pair(known_value(&o.campus), known_value(&o.campus_name)),
            Self::Exam(s) => pair(known_value(&s.exam_code), known_value(&s.exam_code_text)),
        }
    }

    fn dynamic_case(self) -> Case {
        match self {
            Self::Subject(_) => Case::Display,
            Self::Core(_) => Case::AsciiUpper,
            _ => Case::Lower,
        }
    }
}

// Rust's Unicode lowercasing has one context-sensitive mapping, capital sigma.
// Ask the standard library about one neighboring scalar at a time, so even an
// arbitrarily long sequence of case-ignorable characters requires bounded storage.
fn adjacent_cased(chars: impl Iterator<Item = char>) -> bool {
    for c in chars {
        if c.is_ascii_alphabetic() {
            return true;
        }
        if c.is_ascii_digit() || c.is_whitespace() {
            return false;
        }
        let mut probe = String::with_capacity(8);
        probe.push_str("AΣ");
        probe.push(c);
        if probe.to_lowercase().chars().nth(1) == Some('σ') {
            return true;
        }
        probe.push('A');
        if probe.to_lowercase().chars().nth(1) == Some('ς') {
            return false;
        }
    }
    false
}

impl Text<'_> {
    fn parts(&self) -> impl Iterator<Item = (&str, bool)> {
        let (head, upper, words, suffix) = match self {
            Self::Plain(v) => (*v, false, false, None),
            Self::Upper(v) => (*v, true, false, None),
            Self::Words(v) => (*v, false, true, None),
            Self::CodeLabel(c, d) => (*c, true, false, Some(*d)),
        };
        (!words)
            .then_some((head, upper))
            .into_iter()
            .chain(
                words
                    .then_some(head)
                    .into_iter()
                    .flat_map(str::split_whitespace)
                    .enumerate()
                    .flat_map(|(i, w)| {
                        (i != 0)
                            .then_some((" ", false))
                            .into_iter()
                            .chain(std::iter::once((w, false)))
                    }),
            )
            .chain(
                suffix
                    .into_iter()
                    .flat_map(|s| [(" · ", false), (s, false)]),
            )
    }

    fn chars(&self, case: Case) -> impl Iterator<Item = char> {
        self.parts().flat_map(move |(s, upper)| {
            s.char_indices().flat_map(move |(i, c)| {
                let v = if upper { c.to_ascii_uppercase() } else { c };
                let direct = match case {
                    Case::Display => Some(v),
                    Case::AsciiUpper => Some(v.to_ascii_uppercase()),
                    Case::Lower if v == 'Σ' => Some(
                        if adjacent_cased(s[..i].chars().rev())
                            && !adjacent_cased(s[i + c.len_utf8()..].chars())
                        {
                            'ς'
                        } else {
                            'σ'
                        },
                    ),
                    Case::Lower => None,
                };
                direct.into_iter().chain(
                    direct
                        .is_none()
                        .then(|| v.to_lowercase())
                        .into_iter()
                        .flatten(),
                )
            })
        })
    }

    fn len(&self, case: Case) -> usize {
        self.parts()
            .map(|(s, _)| {
                if matches!(case, Case::Lower) && !s.is_ascii() {
                    s.chars()
                        .flat_map(char::to_lowercase)
                        .map(char::len_utf8)
                        .sum()
                } else {
                    s.len()
                }
            })
            .sum()
    }

    fn owned(&self, case: Case) -> String {
        let len = self.len(case);
        #[cfg(test)]
        DICTIONARY_TEXT_ALLOC.with(|v| v.set(v.get().max(len)));
        let mut out = String::with_capacity(len);
        if matches!(case, Case::Lower) {
            for c in self.chars(case) {
                out.push(c);
            }
        } else {
            for (s, upper) in self.parts() {
                let start = out.len();
                out.push_str(s);
                match case {
                    Case::AsciiUpper => out[start..].make_ascii_uppercase(),
                    Case::Display if upper => out[start..].make_ascii_uppercase(),
                    _ => {}
                }
            }
        }
        out
    }
}

#[derive(Clone, Copy)]
struct Key<'a, const DYNAMIC: bool>(Input<'a>);

impl<const D: bool> Key<'_, D> {
    fn case(&self) -> Case {
        if D {
            self.0.dynamic_case()
        } else {
            Case::Lower
        }
    }
}

impl<const D: bool> Ord for Key<'_, D> {
    fn cmp(&self, other: &Self) -> Cmp {
        self.0
            .text(false)
            .chars(self.case())
            .cmp(other.0.text(false).chars(other.case()))
    }
}

impl<const D: bool> PartialOrd for Key<'_, D> {
    fn partial_cmp(&self, other: &Self) -> Option<Cmp> {
        Some(self.cmp(other))
    }
}

impl<const D: bool> PartialEq for Key<'_, D> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Equal
    }
}

impl<const D: bool> Eq for Key<'_, D> {}

struct Budget<F> {
    bytes: u64,
    reserve: F,
}

impl<F: Fn(u64) -> Result<(), PreparedServingError>> Budget<F> {
    fn add(&mut self, n: usize) -> Result<(), PreparedServingError> {
        let next = self.bytes.saturating_add(n as u64);
        (self.reserve)(next)?;
        self.bytes = next;
        Ok(())
    }

    fn sub(&mut self, n: usize) {
        self.bytes = self.bytes.saturating_sub(n as u64);
    }

    fn dynamic<'a>(
        &mut self,
        set: &mut BTreeSet<Key<'a, true>>,
        input: Input<'a>,
    ) -> Result<(), PreparedServingError> {
        let key = Key(input);
        if !set.contains(&key) {
            let first_offset = if set.is_empty() { size_of::<u32>() } else { 0 };
            self.add(first_offset + size_of::<u32>() + input.text(false).len(key.case()))?;
            set.insert(key);
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static DICTIONARY_TEXT_ALLOC: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use FilterOptionsFieldV2 as OptionField;

const OPTION_FIELDS: [(OptionField, FilterFieldId); 5] = [
    (
        OptionField::CourseNumberBand,
        FilterFieldId::CourseNumberBand,
    ),
    (OptionField::CourseLevel, FilterFieldId::CourseLevel),
    (OptionField::Instructor, FilterFieldId::SectionInstructor),
    (
        OptionField::MeetingLocation,
        FilterFieldId::SectionMeetingLocation,
    ),
    (OptionField::ExamCode, FilterFieldId::SectionExam),
];

const DYNAMIC_ONLY: [FilterFieldId; 2] =
    [FilterFieldId::CourseSubject, FilterFieldId::CourseCoreCode];

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct PreparedTargetDictionary {
    keywords: CompactKeywords,
    options: [CompactOptionSet; OPTION_FIELDS.len()],
    dynamic: [CompactStrSet; DYNAMIC_ONLY.len()],
}

fn ascii_fold(s: &str) -> impl Iterator<Item = u8> + Clone + '_ {
    s.bytes().map(|b| b.to_ascii_lowercase())
}

fn contains_ascii_case_insensitive(haystack: &str, ascii_lower_needle: &str) -> bool {
    if ascii_lower_needle.is_empty() {
        return true;
    }
    let needle = ascii_lower_needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

impl PreparedTargetDictionary {
    pub(super) fn contains(&self, field: FilterFieldId, normalized: &str) -> bool {
        if field == FilterFieldId::CourseText {
            return self.keywords.contains_ascii_lower(normalized);
        }
        if let Some(i) = DYNAMIC_ONLY.iter().position(|&f| f == field) {
            return self.dynamic[i].contains(normalized);
        }
        OPTION_FIELDS
            .iter()
            .position(|&(_, f)| f == field)
            .is_some_and(|i| self.options[i].contains_lowercase(normalized))
    }

    pub(super) fn merge_options(
        &self,
        field: OptionField,
        ascii: Option<&str>,
        unicode: Option<&str>,
        merged: &mut BTreeMap<String, FilterOptionV2>,
    ) -> Result<(), PreparedServingError> {
        if field == OptionField::Keyword {
            for index in 0..self.keywords.len() {
                let flag = self.keywords.flags[index];
                if flag == 0 {
                    continue;
                }
                let value = self.keywords.value(index);
                if ascii.is_none()
                    || ((flag & KEYWORD_DISPLAY_FTS != 0)
                        && ascii.is_some_and(|q| contains_ascii_case_insensitive(value, q)))
                    || ((flag & KEYWORD_DISPLAY_IDENTIFIER != 0)
                        && unicode.is_some_and(|q| value.to_lowercase().contains(q)))
                {
                    insert_prepared_option(
                        merged,
                        value.to_owned(),
                        self.keywords.label(index).to_owned(),
                    );
                }
            }
            return Ok(());
        }
        let slot = OPTION_FIELDS
            .iter()
            .position(|&(f, _)| f == field)
            .ok_or(PreparedServingError::PreparedDictionaryUnavailable)?;
        let options = &self.options[slot];
        for index in 0..options.len() {
            let value = options.value(index);
            let label = options.label(index);
            if field != OptionField::Instructor
                || unicode.is_none_or(|q| {
                    value.to_lowercase().contains(q)
                        || (label != value && label.to_lowercase().contains(q))
                })
            {
                insert_prepared_option(merged, value.to_owned(), label.to_owned());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn has_keyword_fts_value(&self, token: &str) -> bool {
        (0..self.keywords.len()).any(|idx| {
            self.keywords.value(idx) == token
                && (self.keywords.flags[idx] & KEYWORD_DISPLAY_FTS != 0)
        })
    }

    #[cfg(test)]
    pub(super) fn core_codes(&self) -> Vec<String> {
        self.dynamic[1].iter().map(str::to_owned).collect()
    }
}

pub(super) fn prepared_dictionary_estimated_bytes(dictionary: &PreparedTargetDictionary) -> u64 {
    let mut bytes = (size_of::<PreparedTargetDictionary>() as u64)
        .saturating_add(dictionary.keywords.heap_bytes());
    for options in &dictionary.options {
        bytes = bytes.saturating_add(options.heap_bytes());
    }
    for dynamic in &dictionary.dynamic {
        bytes = bytes.saturating_add(dynamic.heap_bytes());
    }
    bytes
}

pub(super) const fn base_bytes() -> usize {
    size_of::<PreparedTargetDictionary>()
}

pub(super) const fn keyword_minimum_bytes(count: u64, text: u64) -> u64 {
    if count == 0 {
        0
    } else {
        text.saturating_add((count + 1).saturating_mul(size_of::<u32>() as u64))
            .saturating_add(count)
    }
}

struct RawKeyword<'a> {
    text: &'a str,
    fts: bool,
    identifier: bool,
}

fn build_keywords(
    catalog: &NormalizedCatalogV1,
    fts_terms: &CompactStrSet,
    cancel: Option<&PreparedRebuildCancellation>,
    budget: &mut Budget<impl Fn(u64) -> Result<(), PreparedServingError>>,
) -> Result<CompactKeywords, PreparedServingError> {
    let mut identifiers = catalog
        .course_groups
        .iter()
        .map(|g| g.key.course_string().as_str())
        .collect::<BTreeSet<_>>();
    if !fts_terms.is_empty() {
        budget.add(
            (fts_terms.len() + 1) * size_of::<u32>() + fts_terms.len() + fts_terms.data_len(),
        )?;
    }
    let mut raw = Vec::with_capacity(fts_terms.len() + identifiers.len());
    for term in fts_terms.iter() {
        check_prepared_rebuild_cancellation(cancel)?;
        let identifier = identifiers.remove(term);
        raw.push(RawKeyword {
            text: term,
            fts: true,
            identifier,
        });
    }
    let mut empty_so_far = raw.is_empty();
    for id in identifiers {
        check_prepared_rebuild_cancellation(cancel)?;
        let first_offset = if empty_so_far { size_of::<u32>() } else { 0 };
        empty_so_far = false;
        budget.add(first_offset + size_of::<u32>() + 1 + id.len())?;
        raw.push(RawKeyword {
            text: id,
            fts: false,
            identifier: true,
        });
    }
    if raw.is_empty() {
        return Ok(CompactKeywords::default());
    }
    raw.sort_unstable_by(|a, b| {
        ascii_fold(a.text)
            .cmp(ascii_fold(b.text))
            .then_with(|| a.text.cmp(b.text))
    });

    // Unicode display groups can span nonadjacent slots in the ASCII search order.
    // Sort only the slot numbers so the spelling arena keeps its original order.
    let count =
        u32::try_from(raw.len()).map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
    check_prepared_rebuild_cancellation(cancel)?;
    let mut slots: Vec<u32> = (0..count).collect();
    let key = |i: u32| Key::<false>(Input::Keyword(raw[i as usize].text));
    slots.sort_unstable_by_key(|&i| key(i));

    // Tie-break by sorted FTS spelling first, then by sorted course ID.
    let priority = |i: u32| (!raw[i as usize].fts, raw[i as usize].text);
    let label_priority = |i: u32| (std::cmp::Reverse(raw[i as usize].text.len()), priority(i));
    let mut flags = vec![0u8; raw.len()];
    let mut label_overrides = Vec::new();
    for group in slots.chunk_by(|&a, &b| key(a) == key(b)) {
        let mut val_idx = group[0];
        let mut lbl_idx = group[0];
        for &i in group {
            check_prepared_rebuild_cancellation(cancel)?;
            if priority(i) < priority(val_idx) {
                val_idx = i;
            }
            if label_priority(i) < label_priority(lbl_idx) {
                lbl_idx = i;
            }
        }
        let winner = &raw[val_idx as usize];
        let mut flag = 0u8;
        if winner.fts {
            flag |= KEYWORD_DISPLAY_FTS;
        }
        if winner.identifier {
            flag |= KEYWORD_DISPLAY_IDENTIFIER;
        }
        debug_assert_ne!(flag, 0);
        flags[val_idx as usize] = flag;
        if val_idx != lbl_idx {
            budget.add(size_of::<(u32, u32)>())?;
            label_overrides.push((val_idx, lbl_idx));
        }
    }
    drop(slots);
    label_overrides.sort_unstable_by_key(|&(v, _)| v);

    let total_bytes = raw.iter().map(|item| item.text.len()).sum();
    let mut builder = CompactStrListBuilder::with_capacity(raw.len(), total_bytes);
    for item in raw {
        builder.push(item.text)?;
    }

    Ok(CompactKeywords {
        spellings: builder.finish(),
        flags: flags.into_boxed_slice(),
        label_overrides: label_overrides.into_boxed_slice(),
    })
}

fn has_label_override(value_input: Input<'_>, label_input: Input<'_>) -> bool {
    value_input
        .text(false)
        .chars(Case::Display)
        .ne(label_input.text(true).chars(Case::Display))
}

fn label_override_bytes(value_input: Input<'_>, label_input: Input<'_>) -> usize {
    if has_label_override(value_input, label_input) {
        size_of::<(u32, Box<str>)>() + label_input.text(true).len(Case::Display)
    } else {
        0
    }
}

fn add_option<'a>(
    plan: &mut BTreeMap<Key<'a, false>, Input<'a>>,
    budget: &mut Budget<impl Fn(u64) -> Result<(), PreparedServingError>>,
    input: Input<'a>,
) -> Result<(), PreparedServingError> {
    let value_len = input.text(false).len(Case::Display);
    if value_len == 0 {
        return Ok(());
    }
    let label_len = input.text(true).len(Case::Display);
    let was_empty = plan.is_empty();
    match plan.entry(Key(input)) {
        std::collections::btree_map::Entry::Vacant(e) => {
            let first_offset = if was_empty { size_of::<u32>() } else { 0 };
            let override_bytes = label_override_bytes(input, input);
            budget.add(first_offset + size_of::<u32>() + value_len + override_bytes)?;
            e.insert(input);
        }
        std::collections::btree_map::Entry::Occupied(mut e) => {
            let old = e.get().text(true).len(Case::Display);
            if label_len > old {
                let value_input = e.key().0;
                let old_override = label_override_bytes(value_input, *e.get());
                let new_override = label_override_bytes(value_input, input);
                if new_override >= old_override {
                    budget.add(new_override - old_override)?;
                } else {
                    budget.sub(old_override - new_override);
                }
                e.insert(input);
            }
        }
    }
    Ok(())
}

fn pack_dynamic_set(
    dynamic: BTreeSet<Key<'_, true>>,
) -> Result<CompactStrSet, PreparedServingError> {
    if dynamic.is_empty() {
        return Ok(CompactStrSet::default());
    }
    let count = dynamic.len();
    let total_bytes = dynamic.iter().map(|k| k.0.text(false).len(k.case())).sum();
    let mut builder = CompactStrListBuilder::with_capacity(count, total_bytes);
    for k in dynamic {
        let owned = k.0.text(false).owned(k.case());
        builder.push(&owned)?;
    }
    Ok(CompactStrSet(builder.finish()))
}

pub(super) fn build(
    catalog: &NormalizedCatalogV1,
    fts_terms: &CompactStrSet,
    cancel: Option<&PreparedRebuildCancellation>,
    reserve: impl Fn(u64) -> Result<(), PreparedServingError>,
) -> Result<(PreparedTargetDictionary, u64), PreparedServingError> {
    let mut budget = Budget { bytes: 0, reserve };
    budget.add(base_bytes())?;
    let mut dictionary = PreparedTargetDictionary {
        keywords: build_keywords(catalog, fts_terms, cancel, &mut budget)?,
        ..Default::default()
    };

    for (slot, (field, _)) in dictionary.options.iter_mut().zip(OPTION_FIELDS) {
        let mut plan: BTreeMap<Key<'_, false>, Input<'_>> = BTreeMap::new();
        let mut add = |input| {
            check_prepared_rebuild_cancellation(cancel)?;
            add_option(&mut plan, &mut budget, input)
        };
        match field {
            OptionField::Keyword => unreachable!("separate keyword arena"),
            OptionField::CourseNumberBand => {
                // Both strings are bounded decimal representations of a u32 (at most 10 bands).
                check_prepared_rebuild_cancellation(cancel)?;
                let bands = crate::query_service::collect_catalog_options(&[catalog], field, None);
                if bands.is_empty() {
                    *slot = CompactOptionSet::default();
                    continue;
                }
                let total_value_bytes = bands.values().map(|o| o.value.len()).sum::<usize>();
                let override_count = bands.values().filter(|o| o.label != o.value).count();
                let override_bytes = bands
                    .values()
                    .filter(|o| o.label != o.value)
                    .map(|o| size_of::<(u32, Box<str>)>() + o.label.len())
                    .sum::<usize>();
                budget.add(
                    (bands.len() + 1) * size_of::<u32>() + total_value_bytes + override_bytes,
                )?;
                let mut values_builder =
                    CompactStrListBuilder::with_capacity(bands.len(), total_value_bytes);
                let mut label_overrides = Vec::with_capacity(override_count);
                for (idx, option) in bands.into_values().enumerate() {
                    values_builder.push(&option.value)?;
                    if option.label != option.value {
                        let entry_slot = u32::try_from(idx)
                            .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
                        label_overrides.push((entry_slot, option.label.into_boxed_str()));
                    }
                }
                *slot = CompactOptionSet {
                    values: values_builder.finish(),
                    label_overrides: label_overrides.into_boxed_slice(),
                };
                continue;
            }
            OptionField::CourseLevel => {
                for v in &catalog.course_variants {
                    if let Some(s) = known_value(&v.level) {
                        add(Input::Level(s.trim()))?;
                    }
                }
            }
            OptionField::Instructor => {
                for s in &catalog.sections {
                    if let Some(names) = known_value(&s.instructors) {
                        for name in names {
                            add(Input::Instructor(name))?;
                        }
                    }
                }
            }
            OptionField::MeetingLocation => {
                for o in &catalog.occurrences {
                    add(Input::Location(o))?;
                }
            }
            OptionField::ExamCode => {
                for s in &catalog.sections {
                    add(Input::Exam(s))?;
                }
            }
        }

        if plan.is_empty() {
            *slot = CompactOptionSet::default();
            continue;
        }
        let total_value_bytes = plan
            .keys()
            .map(|k| k.0.text(false).len(Case::Display))
            .sum();
        let override_count = plan
            .iter()
            .filter(|(k, l)| has_label_override(k.0, **l))
            .count();
        let mut values_builder =
            CompactStrListBuilder::with_capacity(plan.len(), total_value_bytes);
        let mut label_overrides = Vec::with_capacity(override_count);
        for (idx, (k, l)) in plan.into_iter().enumerate() {
            let value = k.0.text(false).owned(Case::Display);
            values_builder.push(&value)?;
            if has_label_override(k.0, l) {
                let entry_slot = u32::try_from(idx)
                    .map_err(|_| PreparedServingError::StoredIntegerOutOfRange)?;
                let label = l.text(true).owned(Case::Display).into_boxed_str();
                label_overrides.push((entry_slot, label));
            }
        }
        *slot = CompactOptionSet {
            values: values_builder.finish(),
            label_overrides: label_overrides.into_boxed_slice(),
        };
    }

    for (slot, filter) in dictionary.dynamic.iter_mut().zip(DYNAMIC_ONLY) {
        let mut dynamic = BTreeSet::new();
        for v in &catalog.course_variants {
            check_prepared_rebuild_cancellation(cancel)?;
            if filter == FilterFieldId::CourseSubject {
                if let Some(s) = known_value(&v.subject_code) {
                    budget.dynamic(&mut dynamic, Input::Subject(s))?;
                }
            } else if let Some(codes) = known_value(&v.core_codes) {
                for c in codes {
                    budget.dynamic(&mut dynamic, Input::Core(c))?;
                }
            }
        }
        *slot = pack_dynamic_set(dynamic)?;
    }

    let bytes = prepared_dictionary_estimated_bytes(&dictionary);
    debug_assert_eq!(budget.bytes, bytes);
    Ok((dictionary, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared_serving::term_residency::fixture;
    use bcsp_contracts::CourseGroupKey;

    #[test]
    fn keyword_slots_preserve_source_flags_and_unicode_label_winners() {
        let key = TermCampusKey::try_new("92026", "NB").unwrap();
        let mut db = OperationalStorage::open_in_memory().unwrap();
        fixture::publish_target_catalog(&mut db, &key, 0);
        let mut catalog =
            to_normalized_catalog_v1(&db.published_catalog_snapshot(&key).unwrap().unwrap())
                .unwrap();
        catalog.course_groups.push(catalog.course_groups[0].clone());
        for (group, id) in catalog
            .course_groups
            .iter_mut()
            .zip(["BOTH", "K-ID", "ONLY"])
        {
            group.key = CourseGroupKey::try_new("92026", "NB", id).unwrap();
        }
        let terms = CompactStrSet::from_iter_str([
            "K", "k", "K", "aK", "aK", "BOTH", "k-id", "ΓΣ", "γς", "İ", "i\u{307}", "solo",
        ])
        .unwrap();
        let mut budget = Budget {
            bytes: 0,
            reserve: |_| Ok(()),
        };
        let packed = build_keywords(&catalog, &terms, None, &mut budget).unwrap();
        // Exact slots from the original grouping. K and the Kelvin sign share a
        // display key despite being separated in the ASCII search order.
        assert_eq!(
            packed.spellings.iter().collect::<Vec<_>>(),
            [
                "aK", "aK", "BOTH", "i\u{307}", "K", "k", "K-ID", "k-id", "ONLY", "solo", "İ",
                "ΓΣ", "γς", "K"
            ]
        );
        assert_eq!(&*packed.flags, &[1, 0, 3, 1, 1, 0, 0, 1, 2, 1, 0, 1, 0, 0]);
        assert_eq!(&*packed.label_overrides, &[(0, 1), (4, 13)]);
        assert_eq!(budget.bytes, packed.heap_bytes());
    }
}
