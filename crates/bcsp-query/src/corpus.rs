use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use bcsp_contracts::{
    CatalogContentVersion, CatalogFieldKnowledge, CatalogFieldPresence, CatalogOccurrenceKeyV1,
    CourseGroupKey, CourseVariantKey, NormalizedCatalogV1, NormalizedCourseGroupV1,
    NormalizedCourseVariantV1, NormalizedOccurrenceV1, NormalizedSectionV1, SectionKey,
    TermCampusKey,
};
use thiserror::Error;

/// Validated, read-only view over one term's target snapshots.
///
/// A corpus intentionally accepts multiple campus snapshots. Section indexes
/// are therefore never treated as globally unique; the full `SectionKey` is
/// used for every relationship and lookup.
#[derive(Debug)]
pub struct CatalogCorpus<'a> {
    term: &'a str,
    target_versions: BTreeMap<&'a TermCampusKey, CatalogContentVersion>,
    groups: BTreeMap<&'a CourseGroupKey, &'a NormalizedCourseGroupV1>,
    variants: BTreeMap<&'a CourseVariantKey, &'a NormalizedCourseVariantV1>,
    sections: BTreeMap<&'a SectionKey, &'a NormalizedSectionV1>,
    occurrences: BTreeMap<&'a CatalogOccurrenceKeyV1, &'a NormalizedOccurrenceV1>,
}

/// Build-once, owned Catalog indexes used by the prepared serving path.
///
/// The normalized Catalog snapshots remain shared through `Arc`; only their
/// identity-to-position indexes are owned here. This avoids both self-
/// referential storage and rebuilding the complete corpus for every request.
#[derive(Debug)]
pub struct PreparedCatalogCorpus {
    term: Box<str>,
    targets: Box<[PreparedTargetIndex]>,
}

#[derive(Debug)]
struct PreparedTargetIndex {
    catalog: Arc<NormalizedCatalogV1>,
    group_order: Box<[u32]>,
    section_order: Box<[u32]>,
    groups: CompactIndex,
    variants: CompactIndex,
    sections: CompactIndex,
    occurrences: CompactIndex,
}

const COLLISION_SLOT_FLAG: u32 = 1 << 31;

/// Sorted array-backed hash index replacing per-target `BTreeMap` trees.
///
/// Unique hashes are stored in `hashes` with a parallel `slots` array:
/// - When `slot & COLLISION_SLOT_FLAG == 0`, `slot` is the direct entity index.
/// - When `slot & COLLISION_SLOT_FLAG != 0`, `slot & !COLLISION_SLOT_FLAG` is
///   the offset in `collisions` where `[count, idx_0, ..., idx_{count-1}]`
///   is stored in ascending entity order.
#[derive(Debug)]
pub(crate) struct CompactIndex {
    hashes: Box<[u64]>,
    slots: Box<[u32]>,
    collisions: Box<[u32]>,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum CorpusError {
    #[error("catalog corpus construction was cancelled")]
    Cancelled,
    #[error("catalog corpus must contain at least one target snapshot")]
    Empty,
    #[error("all catalog target snapshots in a corpus must have one term")]
    MixedTerms,
    #[error("catalog corpus contains the same target snapshot more than once")]
    DuplicateTarget,
    #[error("catalog entity identity does not match its target snapshot")]
    TargetMismatch,
    #[error("catalog corpus contains a duplicate course group key")]
    DuplicateCourseGroup,
    #[error("catalog corpus contains a duplicate course variant key")]
    DuplicateCourseVariant,
    #[error("catalog corpus contains a duplicate section key")]
    DuplicateSection,
    #[error("catalog corpus contains a duplicate occurrence key")]
    DuplicateOccurrence,
    #[error("a course group references an unknown or foreign variant")]
    InvalidGroupVariantReference,
    #[error("a course variant references an unknown or foreign section")]
    InvalidVariantSectionReference,
    #[error("a section references an unknown or foreign occurrence")]
    InvalidSectionOccurrenceReference,
    #[error("an occurrence belongs to an unknown section")]
    OrphanOccurrence,
}

impl<'a> CatalogCorpus<'a> {
    pub fn try_new(catalogs: &'a [NormalizedCatalogV1]) -> Result<Self, CorpusError> {
        Self::try_new_from_refs(catalogs.iter().collect::<Vec<_>>().as_slice())
    }

    pub fn try_new_from_refs(catalogs: &[&'a NormalizedCatalogV1]) -> Result<Self, CorpusError> {
        Self::try_new_from_refs_with_cancellation(catalogs, &mut || false)
    }

    fn try_new_from_refs_with_cancellation(
        catalogs: &[&'a NormalizedCatalogV1],
        cancellation: &mut impl FnMut() -> bool,
    ) -> Result<Self, CorpusError> {
        if cancellation() {
            return Err(CorpusError::Cancelled);
        }
        let Some(first) = catalogs.first().copied() else {
            return Err(CorpusError::Empty);
        };
        let term = first.target.term().as_str();
        if catalogs
            .iter()
            .any(|catalog| catalog.target.term().as_str() != term)
        {
            return Err(CorpusError::MixedTerms);
        }

        let mut groups = BTreeMap::new();
        let mut variants = BTreeMap::new();
        let mut sections = BTreeMap::new();
        let mut occurrences = BTreeMap::new();
        let mut targets = BTreeSet::new();
        let mut target_versions = BTreeMap::new();
        for &catalog in catalogs {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            if !targets.insert(&catalog.target) {
                return Err(CorpusError::DuplicateTarget);
            }
            target_versions.insert(&catalog.target, catalog.content_version);
            for group in &catalog.course_groups {
                if cancellation() {
                    return Err(CorpusError::Cancelled);
                }
                if group.key.target() != catalog.target {
                    return Err(CorpusError::TargetMismatch);
                }
                if groups.insert(&group.key, group).is_some() {
                    return Err(CorpusError::DuplicateCourseGroup);
                }
            }
            for variant in &catalog.course_variants {
                if cancellation() {
                    return Err(CorpusError::Cancelled);
                }
                if variant.key.group().target() != catalog.target {
                    return Err(CorpusError::TargetMismatch);
                }
                if variants.insert(&variant.key, variant).is_some() {
                    return Err(CorpusError::DuplicateCourseVariant);
                }
            }
            for section in &catalog.sections {
                if cancellation() {
                    return Err(CorpusError::Cancelled);
                }
                if section.key.target() != catalog.target
                    || section.variant_key.group().target() != catalog.target
                {
                    return Err(CorpusError::TargetMismatch);
                }
                if sections.insert(&section.key, section).is_some() {
                    return Err(CorpusError::DuplicateSection);
                }
            }
            for occurrence in &catalog.occurrences {
                if cancellation() {
                    return Err(CorpusError::Cancelled);
                }
                if occurrence.key.section.target() != catalog.target {
                    return Err(CorpusError::TargetMismatch);
                }
                if occurrences.insert(&occurrence.key, occurrence).is_some() {
                    return Err(CorpusError::DuplicateOccurrence);
                }
            }
        }

        for group in groups.values() {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            if group.variant_keys.is_empty() {
                return Err(CorpusError::InvalidGroupVariantReference);
            }
            let mut seen = BTreeSet::new();
            for key in &group.variant_keys {
                if cancellation() {
                    return Err(CorpusError::Cancelled);
                }
                if key.group() != &group.key || !seen.insert(key) || !variants.contains_key(key) {
                    return Err(CorpusError::InvalidGroupVariantReference);
                }
            }
        }
        for variant in variants.values() {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            let Some(group) = groups.get(variant.key.group()) else {
                return Err(CorpusError::InvalidGroupVariantReference);
            };
            if !group.variant_keys.contains(&variant.key) {
                return Err(CorpusError::InvalidGroupVariantReference);
            }
            let mut seen = BTreeSet::new();
            for key in &variant.section_keys {
                if cancellation() {
                    return Err(CorpusError::Cancelled);
                }
                let Some(section) = sections.get(key) else {
                    return Err(CorpusError::InvalidVariantSectionReference);
                };
                if section.variant_key != variant.key || !seen.insert(key) {
                    return Err(CorpusError::InvalidVariantSectionReference);
                }
            }
        }
        for section in sections.values() {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            let Some(variant) = variants.get(&section.variant_key) else {
                return Err(CorpusError::InvalidVariantSectionReference);
            };
            if !variant.section_keys.contains(&section.key) {
                return Err(CorpusError::InvalidVariantSectionReference);
            }
            if let CatalogFieldKnowledge::Known {
                presence: CatalogFieldPresence::Present { value: keys },
            } = &section.occurrence_keys
            {
                let mut seen = BTreeSet::new();
                for key in keys {
                    if cancellation() {
                        return Err(CorpusError::Cancelled);
                    }
                    if key.section != section.key
                        || !seen.insert(key)
                        || !occurrences.contains_key(key)
                    {
                        return Err(CorpusError::InvalidSectionOccurrenceReference);
                    }
                }
            }
        }
        for occurrence in occurrences.values() {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            let Some(section) = sections.get(&occurrence.key.section) else {
                return Err(CorpusError::OrphanOccurrence);
            };
            match &section.occurrence_keys {
                CatalogFieldKnowledge::Known {
                    presence: CatalogFieldPresence::Present { value: keys },
                } if keys.contains(&occurrence.key) => {}
                _ => return Err(CorpusError::InvalidSectionOccurrenceReference),
            }
        }

        Ok(Self {
            term,
            target_versions,
            groups,
            variants,
            sections,
            occurrences,
        })
    }

    pub const fn term(&self) -> &str {
        self.term
    }

    pub fn groups(
        &self,
    ) -> impl DoubleEndedIterator<Item = &'a NormalizedCourseGroupV1> + ExactSizeIterator + '_ {
        self.groups.values().copied()
    }

    pub fn group(&self, key: &CourseGroupKey) -> Option<&'a NormalizedCourseGroupV1> {
        self.groups.get(key).copied()
    }

    pub fn sections(
        &self,
    ) -> impl DoubleEndedIterator<Item = &'a NormalizedSectionV1> + ExactSizeIterator + '_ {
        self.sections.values().copied()
    }

    pub fn target_versions(
        &self,
    ) -> impl ExactSizeIterator<Item = (&'a TermCampusKey, CatalogContentVersion)> + '_ {
        self.target_versions
            .iter()
            .map(|(target, version)| (*target, *version))
    }

    pub fn variant(&self, key: &CourseVariantKey) -> Option<&'a NormalizedCourseVariantV1> {
        self.variants.get(key).copied()
    }

    pub fn section(&self, key: &SectionKey) -> Option<&'a NormalizedSectionV1> {
        self.sections.get(key).copied()
    }

    pub fn occurrence(&self, key: &CatalogOccurrenceKeyV1) -> Option<&'a NormalizedOccurrenceV1> {
        self.occurrences.get(key).copied()
    }

    pub fn variants_for(
        &self,
        group: &NormalizedCourseGroupV1,
    ) -> Vec<&'a NormalizedCourseVariantV1> {
        group
            .variant_keys
            .iter()
            .map(|key| self.variants[key])
            .collect()
    }

    pub fn sections_for(
        &self,
        variant: &NormalizedCourseVariantV1,
    ) -> Vec<&'a NormalizedSectionV1> {
        variant
            .section_keys
            .iter()
            .map(|key| self.sections[key])
            .collect()
    }

    pub fn known_occurrences_for(
        &self,
        section: &NormalizedSectionV1,
    ) -> Option<Vec<&'a NormalizedOccurrenceV1>> {
        match &section.occurrence_keys {
            CatalogFieldKnowledge::Known {
                presence: CatalogFieldPresence::Present { value: keys },
            } => Some(keys.iter().map(|key| self.occurrences[key]).collect()),
            _ => None,
        }
    }
}

impl PreparedCatalogCorpus {
    pub fn try_new(
        catalogs: impl IntoIterator<Item = Arc<NormalizedCatalogV1>>,
    ) -> Result<Self, CorpusError> {
        Self::try_new_with_cancellation(catalogs, || false)
    }

    pub fn try_new_with_cancellation(
        catalogs: impl IntoIterator<Item = Arc<NormalizedCatalogV1>>,
        mut cancellation: impl FnMut() -> bool,
    ) -> Result<Self, CorpusError> {
        if cancellation() {
            return Err(CorpusError::Cancelled);
        }
        let catalogs = catalogs.into_iter().collect::<Vec<_>>();
        let catalog_refs = catalogs.iter().map(Arc::as_ref).collect::<Vec<_>>();
        // Reuse the reference oracle's complete identity and relationship
        // validation once, before publishing the owned indexes.
        CatalogCorpus::try_new_from_refs_with_cancellation(&catalog_refs, &mut cancellation)?;

        let term: Box<str> = catalogs
            .first()
            .expect("validated non-empty Catalog corpus")
            .target
            .term()
            .as_str()
            .into();
        let mut targets = Vec::with_capacity(catalogs.len());
        for catalog in catalogs {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            let mut group_order = (0..catalog.course_groups.len())
                .map(entity_index_to_u32)
                .collect::<Vec<_>>();
            group_order.sort_unstable_by(|left, right| {
                catalog.course_groups[*left as usize]
                    .key
                    .cmp(&catalog.course_groups[*right as usize].key)
            });
            let mut section_order = (0..catalog.sections.len())
                .map(entity_index_to_u32)
                .collect::<Vec<_>>();
            section_order.sort_unstable_by(|left, right| {
                catalog.sections[*left as usize]
                    .key
                    .cmp(&catalog.sections[*right as usize].key)
            });
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            targets.push(PreparedTargetIndex {
                group_order: group_order.into_boxed_slice(),
                section_order: section_order.into_boxed_slice(),
                groups: CompactIndex::build_with_cancellation(
                    catalog.course_groups.iter().map(|group| &group.key),
                    &mut cancellation,
                )?,
                variants: CompactIndex::build_with_cancellation(
                    catalog.course_variants.iter().map(|variant| &variant.key),
                    &mut cancellation,
                )?,
                sections: CompactIndex::build_with_cancellation(
                    catalog.sections.iter().map(|section| &section.key),
                    &mut cancellation,
                )?,
                occurrences: CompactIndex::build_with_cancellation(
                    catalog.occurrences.iter().map(|occurrence| &occurrence.key),
                    &mut cancellation,
                )?,
                catalog,
            });
        }
        targets.sort_unstable_by(|left, right| left.catalog.target.cmp(&right.catalog.target));

        Ok(Self {
            term,
            targets: targets.into_boxed_slice(),
        })
    }

    pub fn term(&self) -> &str {
        &self.term
    }

    pub fn contains_target(&self, target: &TermCampusKey) -> bool {
        self.targets
            .binary_search_by(|slot| slot.catalog.target.cmp(target))
            .is_ok()
    }

    pub fn content_version(&self, target: &TermCampusKey) -> Option<CatalogContentVersion> {
        self.targets
            .binary_search_by(|slot| slot.catalog.target.cmp(target))
            .ok()
            .map(|idx| self.targets[idx].catalog.content_version)
    }

    pub fn target_versions(
        &self,
    ) -> impl ExactSizeIterator<Item = (&TermCampusKey, CatalogContentVersion)> + '_ {
        self.targets
            .iter()
            .map(|slot| (&slot.catalog.target, slot.catalog.content_version))
    }

    pub(crate) fn for_each_group_in_targets<'corpus>(
        &'corpus self,
        targets: &[TermCampusKey],
        mut visitor: impl FnMut(&'corpus NormalizedCourseGroupV1),
    ) {
        for target in targets {
            if let Ok(slot_idx) = self
                .targets
                .binary_search_by(|slot| slot.catalog.target.cmp(target))
            {
                let index = &self.targets[slot_idx];
                let catalog = &index.catalog;
                for entity in &index.group_order {
                    visitor(&catalog.course_groups[*entity as usize]);
                }
            }
        }
    }

    pub(crate) fn group(&self, key: &CourseGroupKey) -> Option<&NormalizedCourseGroupV1> {
        let index = self.target_index(key.term().as_str(), key.campus().as_str())?;
        let catalog = &index.catalog;
        lookup_index(&index.groups, &catalog.course_groups, key, |group| {
            &group.key
        })
        .map(|entity| &catalog.course_groups[entity])
    }

    pub(crate) fn variants_for(
        &self,
        group: &NormalizedCourseGroupV1,
    ) -> Vec<&NormalizedCourseVariantV1> {
        let index = self
            .target_index(group.key.term().as_str(), group.key.campus().as_str())
            .expect("validated group target belongs to the prepared corpus");
        let catalog = &index.catalog;
        group
            .variant_keys
            .iter()
            .map(|key| {
                let entity =
                    lookup_index(&index.variants, &catalog.course_variants, key, |variant| {
                        &variant.key
                    })
                    .expect("validated group references a prepared variant");
                &catalog.course_variants[entity]
            })
            .collect()
    }

    pub(crate) fn variant(&self, key: &CourseVariantKey) -> Option<&NormalizedCourseVariantV1> {
        let index =
            self.target_index(key.group().term().as_str(), key.group().campus().as_str())?;
        let catalog = &index.catalog;
        lookup_index(&index.variants, &catalog.course_variants, key, |variant| {
            &variant.key
        })
        .map(|entity| &catalog.course_variants[entity])
    }

    pub(crate) fn for_each_section_in_targets<'corpus>(
        &'corpus self,
        targets: &[TermCampusKey],
        mut visitor: impl FnMut(&'corpus NormalizedSectionV1),
    ) {
        for target in targets {
            if let Ok(slot_idx) = self
                .targets
                .binary_search_by(|slot| slot.catalog.target.cmp(target))
            {
                let index = &self.targets[slot_idx];
                let catalog = &index.catalog;
                for entity in &index.section_order {
                    visitor(&catalog.sections[*entity as usize]);
                }
            }
        }
    }

    pub(crate) fn section(&self, key: &SectionKey) -> Option<&NormalizedSectionV1> {
        let index = self.target_index(key.term().as_str(), key.campus().as_str())?;
        let catalog = &index.catalog;
        lookup_index(&index.sections, &catalog.sections, key, |section| {
            &section.key
        })
        .map(|entity| &catalog.sections[entity])
    }

    pub(crate) fn sections_for<'corpus>(
        &'corpus self,
        variant: &NormalizedCourseVariantV1,
    ) -> impl Iterator<Item = &'corpus NormalizedSectionV1> {
        let group = variant.key.group();
        let index = self
            .target_index(group.term().as_str(), group.campus().as_str())
            .expect("validated variant target belongs to the prepared corpus");
        let catalog = &index.catalog;
        variant.section_keys.iter().map(|key| {
            let entity = lookup_index(&index.sections, &catalog.sections, key, |section| {
                &section.key
            })
            .expect("validated variant references a prepared section");
            &catalog.sections[entity]
        })
    }

    pub(crate) fn known_occurrences_for(
        &self,
        section: &NormalizedSectionV1,
    ) -> Option<Vec<&NormalizedOccurrenceV1>> {
        let index =
            self.target_index(section.key.term().as_str(), section.key.campus().as_str())?;
        let catalog = &index.catalog;
        match &section.occurrence_keys {
            CatalogFieldKnowledge::Known {
                presence: CatalogFieldPresence::Present { value: keys },
            } => Some(
                keys.iter()
                    .map(|key| {
                        let entity = lookup_index(
                            &index.occurrences,
                            &catalog.occurrences,
                            key,
                            |occurrence| &occurrence.key,
                        )
                        .expect("validated section references a prepared occurrence");
                        &catalog.occurrences[entity]
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    /// Only the target index records and packed index slices belong to the
    /// corpus. Catalog payloads and their `Arc` headers are charged once by
    /// the snapshot owner.
    pub fn index_estimated_bytes(&self) -> u64 {
        let mut bytes = usize_to_u64(std::mem::size_of::<Self>())
            .saturating_add(usize_to_u64(self.term.len()))
            .saturating_add(
                usize_to_u64(self.targets.len())
                    .saturating_mul(usize_to_u64(std::mem::size_of::<PreparedTargetIndex>())),
            );
        for index in &self.targets {
            bytes = bytes
                .saturating_add(
                    usize_to_u64(index.group_order.len())
                        .saturating_mul(usize_to_u64(std::mem::size_of::<u32>())),
                )
                .saturating_add(
                    usize_to_u64(index.section_order.len())
                        .saturating_mul(usize_to_u64(std::mem::size_of::<u32>())),
                )
                .saturating_add(index.groups.heap_bytes())
                .saturating_add(index.variants.heap_bytes())
                .saturating_add(index.sections.heap_bytes())
                .saturating_add(index.occurrences.heap_bytes());
        }
        bytes
    }

    pub const fn target_slot_bytes() -> usize {
        std::mem::size_of::<PreparedTargetIndex>()
    }

    pub const fn compact_index_lower_bytes(len: usize) -> usize {
        match len {
            0 => 0,
            1 => std::mem::size_of::<u64>() + std::mem::size_of::<u32>(),
            n => {
                std::mem::size_of::<u64>()
                    + std::mem::size_of::<u32>()
                    + (1 + n) * std::mem::size_of::<u32>()
            }
        }
    }

    pub const fn compact_index_upper_bytes(len: usize) -> usize {
        len * (std::mem::size_of::<u64>() + std::mem::size_of::<u32>())
    }

    pub fn compact_index_exact_bytes<'key, K: Hash + 'key>(
        keys: impl IntoIterator<Item = &'key K>,
    ) -> usize {
        let mut hashes = keys.into_iter().map(key_hash).collect::<Vec<_>>();
        hashes.sort_unstable();
        let mut unique_hashes = 0usize;
        let mut collision_words = 0usize;
        for group in hashes.chunk_by(|left, right| left == right) {
            unique_hashes += 1;
            if group.len() > 1 {
                collision_words += 1 + group.len();
            }
        }
        unique_hashes * (std::mem::size_of::<u64>() + std::mem::size_of::<u32>())
            + collision_words * std::mem::size_of::<u32>()
    }

    fn target_index(&self, term: &str, campus: &str) -> Option<&PreparedTargetIndex> {
        self.targets.iter().find(|index| {
            let target = &index.catalog.target;
            target.term().as_str() == term && target.campus().as_str() == campus
        })
    }
}

impl CompactIndex {
    fn build_with_cancellation<'key, K: Hash + 'key>(
        keys: impl IntoIterator<Item = &'key K>,
        cancellation: &mut impl FnMut() -> bool,
    ) -> Result<Self, CorpusError> {
        let iter = keys.into_iter();
        let mut pairs = Vec::with_capacity(iter.size_hint().0);
        for (index, key) in iter.enumerate() {
            if cancellation() {
                return Err(CorpusError::Cancelled);
            }
            pairs.push((key_hash(key), entity_index_to_u32(index)));
        }
        if cancellation() {
            return Err(CorpusError::Cancelled);
        }
        Self::from_pairs(pairs, |_| Ok(()))
    }

    pub(crate) fn build_checked_with_hasher<'key, K: 'key, E>(
        keys: impl IntoIterator<Item = &'key K>,
        hash: impl Fn(&K) -> u64,
        validate_collision: impl FnMut(&[u32]) -> Result<(), E>,
    ) -> Result<Self, E> {
        let pairs = keys
            .into_iter()
            .enumerate()
            .map(|(index, key)| (hash(key), entity_index_to_u32(index)))
            .collect::<Vec<_>>();
        Self::from_pairs(pairs, validate_collision)
    }

    #[cfg(test)]
    fn build_with_hasher<'key, K: 'key>(
        keys: impl IntoIterator<Item = &'key K>,
        hash: impl Fn(&K) -> u64,
    ) -> Self {
        Self::build_checked_with_hasher::<K, std::convert::Infallible>(keys, hash, |_| Ok(()))
            .expect("infallible compact index construction")
    }

    fn from_pairs<E>(
        mut pairs: Vec<(u64, u32)>,
        mut validate_collision: impl FnMut(&[u32]) -> Result<(), E>,
    ) -> Result<Self, E> {
        // Stable sort preserves original ascending entity order within any hash collision group.
        pairs.sort_by_key(|&(hash, _)| hash);

        let mut unique_hashes = 0usize;
        let mut collision_words = 0usize;
        let mut cursor = 0usize;
        while cursor < pairs.len() {
            let current_hash = pairs[cursor].0;
            let mut end = cursor + 1;
            while end < pairs.len() && pairs[end].0 == current_hash {
                end += 1;
            }
            unique_hashes += 1;
            let run_len = end - cursor;
            if run_len > 1 {
                collision_words += 1 + run_len;
            }
            cursor = end;
        }

        let mut hashes = Vec::with_capacity(unique_hashes);
        let mut slots = Vec::with_capacity(unique_hashes);
        let mut collisions = Vec::with_capacity(collision_words);

        let mut cursor = 0usize;
        while cursor < pairs.len() {
            let current_hash = pairs[cursor].0;
            let mut end = cursor + 1;
            while end < pairs.len() && pairs[end].0 == current_hash {
                end += 1;
            }
            hashes.push(current_hash);
            let run_len = end - cursor;
            if run_len == 1 {
                slots.push(pairs[cursor].1);
            } else {
                let start = entity_index_to_u32(collisions.len());
                slots.push(COLLISION_SLOT_FLAG | start);
                collisions.push(entity_index_to_u32(run_len));
                let group_start = collisions.len();
                for &(_, entity) in &pairs[cursor..end] {
                    collisions.push(entity);
                }
                validate_collision(&collisions[group_start..])?;
            }
            cursor = end;
        }

        Ok(Self {
            hashes: hashes.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            collisions: collisions.into_boxed_slice(),
        })
    }

    pub(crate) fn lookup_with_hasher<T, K: Eq>(
        &self,
        values: &[T],
        key: &K,
        key_of: impl Fn(&T) -> &K,
        hash: impl Fn(&K) -> u64,
    ) -> Option<usize> {
        let target_hash = hash(key);
        let pos = self.hashes.binary_search(&target_hash).ok()?;
        let slot = self.slots[pos];
        if slot & COLLISION_SLOT_FLAG == 0 {
            let index = slot as usize;
            (key_of(&values[index]) == key).then_some(index)
        } else {
            let start = (slot & !COLLISION_SLOT_FLAG) as usize;
            let count = self.collisions[start] as usize;
            self.collisions[start + 1..start + 1 + count]
                .iter()
                .map(|&entity| entity as usize)
                .find(|&index| key_of(&values[index]) == key)
        }
    }

    pub(crate) fn heap_bytes(&self) -> u64 {
        usize_to_u64(self.hashes.len())
            .saturating_mul(usize_to_u64(std::mem::size_of::<u64>()))
            .saturating_add(
                usize_to_u64(self.slots.len())
                    .saturating_mul(usize_to_u64(std::mem::size_of::<u32>())),
            )
            .saturating_add(
                usize_to_u64(self.collisions.len())
                    .saturating_mul(usize_to_u64(std::mem::size_of::<u32>())),
            )
    }

    #[cfg(test)]
    pub(crate) fn bucket_entities(&self, target_hash: u64) -> Option<Vec<usize>> {
        let pos = self.hashes.binary_search(&target_hash).ok()?;
        let slot = self.slots[pos];
        if slot & COLLISION_SLOT_FLAG == 0 {
            Some(vec![slot as usize])
        } else {
            let start = (slot & !COLLISION_SLOT_FLAG) as usize;
            let count = self.collisions[start] as usize;
            Some(
                self.collisions[start + 1..start + 1 + count]
                    .iter()
                    .map(|&entity| entity as usize)
                    .collect(),
            )
        }
    }
}

fn entity_index_to_u32(index: usize) -> u32 {
    let value = u32::try_from(index).expect("compact index entity count exceeds u32 capacity");
    assert!(
        value & COLLISION_SLOT_FLAG == 0,
        "compact index entity count exceeds u31 slot range"
    );
    value
}

fn lookup_index<T, K: Eq + Hash>(
    index: &CompactIndex,
    values: &[T],
    key: &K,
    key_of: impl Fn(&T) -> &K,
) -> Option<usize> {
    index.lookup_with_hasher(values, key, key_of, key_hash)
}

fn key_hash(key: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

fn usize_to_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod prepared_index_tests {
    use super::*;

    fn constant_hash(_: &String) -> u64 {
        7
    }

    #[test]
    fn prepared_corpus_honors_cancellation_before_validation() {
        assert!(matches!(
            PreparedCatalogCorpus::try_new_with_cancellation(
                Vec::<Arc<NormalizedCatalogV1>>::new(),
                || true,
            ),
            Err(CorpusError::Cancelled)
        ));
    }

    #[test]
    fn mixed_hash_runs_retain_source_positions_and_bound_lookups() {
        let values = [31u64, 22, 11, 44, 12];
        let hash = |v: &u64| *v % 10;
        let index = CompactIndex::build_with_hasher(values.iter(), hash);
        assert_eq!(index.bucket_entities(1), Some(vec![0, 2]));
        assert_eq!(index.bucket_entities(2), Some(vec![1, 4]));
        assert_eq!(index.bucket_entities(4), Some(vec![3]));
        assert_eq!(index.heap_bytes(), 3 * 12 + 2 * 12);
        for (expected, value) in values.iter().enumerate() {
            assert_eq!(
                index.lookup_with_hasher(&values, value, |v| v, hash),
                Some(expected)
            );
        }
        for miss in [10, 21, 23, 49] {
            assert_eq!(index.lookup_with_hasher(&values, &miss, |v| v, hash), None);
        }
    }

    #[test]
    fn compact_index_one_bucket_rechecks_the_complete_key() {
        let values = vec!["alpha".to_owned()];
        let index = CompactIndex::build_with_hasher(values.iter(), constant_hash);
        assert_eq!(index.heap_bytes(), 12);
        assert_eq!(
            index.lookup_with_hasher(&values, &"alpha".to_owned(), |value| value, constant_hash),
            Some(0)
        );
        assert_eq!(
            index.lookup_with_hasher(&values, &"beta".to_owned(), |value| value, constant_hash),
            None
        );
    }

    #[test]
    fn compact_index_many_bucket_is_collision_safe_for_hits_and_misses() {
        let values = vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()];
        let index = CompactIndex::build_with_hasher(values.iter(), constant_hash);
        assert_eq!(index.bucket_entities(7), Some(vec![0, 1, 2]));
        assert_eq!(index.heap_bytes(), 28);
        for (expected, value) in values.iter().enumerate() {
            assert_eq!(
                index.lookup_with_hasher(&values, value, |value| value, constant_hash),
                Some(expected)
            );
        }
        assert_eq!(
            index.lookup_with_hasher(&values, &"delta".to_owned(), |value| value, constant_hash),
            None
        );
    }

    #[test]
    fn compact_index_reservation_bounds_match_materialized_heap_bytes() {
        for count in [0usize, 1, 2, 5, 17] {
            let unique_values = (0..count)
                .map(|idx| format!("key-{idx}"))
                .collect::<Vec<_>>();
            let unique_index = CompactIndex::build_with_hasher(unique_values.iter(), key_hash);
            let exact = PreparedCatalogCorpus::compact_index_exact_bytes(unique_values.iter());
            let lower = PreparedCatalogCorpus::compact_index_lower_bytes(count);
            let upper = PreparedCatalogCorpus::compact_index_upper_bytes(count);
            assert_eq!(unique_index.heap_bytes(), exact as u64);
            assert!(lower <= exact && exact <= upper);

            let collided_index =
                CompactIndex::build_with_hasher(unique_values.iter(), constant_hash);
            let collided_bytes = collided_index.heap_bytes() as usize;
            assert!(lower <= collided_bytes && collided_bytes <= upper);
        }
    }
}
