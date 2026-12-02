import type { BcspI18nRuntime } from './runtime';
import type {
  CatalogSynchronicity,
  CatalogModality,
  CatalogUnknownReason,
  FilterSerializationIssue,
  LiveOpenStateV1,
  MatchReasonCode,
  OpenCircuitState,
  OpenEpisodeState,
  OpenFreshnessState,
  OpenRefreshClassification,
  OpenSchedulerLane,
  OpenState,
  OpenUncertaintyReason,
  WatchNotificationMode,
  WatchStoppedV1,
  WatchStartRejectionReason,
  ServiceStatusV2,
  WeekdayV1,
} from '../product';
import type { MessageKey } from './contract';

export const weekdayMessageKeys = {
  MONDAY: 'filter.option.monday',
  TUESDAY: 'filter.option.tuesday',
  WEDNESDAY: 'filter.option.wednesday',
  THURSDAY: 'filter.option.thursday',
  FRIDAY: 'filter.option.friday',
  SATURDAY: 'filter.option.saturday',
  SUNDAY: 'filter.option.sunday',
} as const satisfies Readonly<Record<WeekdayV1, MessageKey>>;

export const openStateMessageKeys = {
  OPEN: 'open.state.open',
  CLOSED: 'open.state.closed',
  UNKNOWN: 'open.state.unknown',
} as const satisfies Readonly<Record<OpenState | LiveOpenStateV1, MessageKey>>;

export const modalityMessageKeys = {
  ON_CAMPUS_OR_IN_PERSON: 'filter.option.on_campus',
  ONLINE: 'filter.option.online',
  HYBRID: 'filter.option.hybrid',
  OTHER: 'filter.option.other',
  UNKNOWN: 'common.unknown',
  UNKNOWN_CONFLICT: 'common.unknown',
} as const satisfies Readonly<Record<CatalogModality, MessageKey>>;

export const synchronicityMessageKeys = {
  SYNC: 'filter.option.sync',
  ASYNC: 'filter.option.async',
  MIXED: 'filter.option.mixed',
  BY_ARRANGEMENT: 'filter.option.by_arrangement',
  UNSPECIFIED: 'filter.option.unspecified',
  UNKNOWN: 'common.unknown',
} as const satisfies Readonly<Record<CatalogSynchronicity, MessageKey>>;

export const catalogUnknownReasonMessageKeys = {
  MISSING: 'catalog.unknown.missing',
  EXPLICIT_NULL: 'catalog.unknown.explicit_null',
  MALFORMED: 'catalog.unknown.malformed',
  SPARSE_EVIDENCE: 'catalog.unknown.sparse_evidence',
  NOT_OBSERVED: 'catalog.unknown.not_observed',
  SOURCE_UNAVAILABLE: 'catalog.unknown.source_unavailable',
  CONFLICTING_EVIDENCE: 'catalog.unknown.conflicting_evidence',
} as const satisfies Readonly<Record<CatalogUnknownReason, MessageKey>>;

export const matchReasonMessageKeys = {
  KNOWN_MISMATCH: 'match.reason.known_mismatch',
  MISSING_RELIABLE_DATA: 'match.reason.missing_reliable_data',
  UNKNOWN_VALUE: 'match.reason.unknown_value',
  TBA: 'match.reason.tba',
  CONFLICTING_EVIDENCE: 'match.reason.conflicting_evidence',
  INVALID_VALUE: 'match.reason.invalid_value',
  SOURCE_UNAVAILABLE: 'match.reason.source_unavailable',
} as const satisfies Readonly<Record<MatchReasonCode, MessageKey>>;

export const freshnessMessageKeys = {
  FRESH: 'freshness.fresh',
  STALE: 'freshness.stale',
  UNKNOWN: 'freshness.unknown',
} as const satisfies Readonly<Record<OpenFreshnessState, MessageKey>>;

export const openUncertaintyMessageKeys = {
  NEVER_OBSERVED: 'open.uncertainty.never_observed',
  STALE_LAST_KNOWN_GOOD: 'open.uncertainty.stale_last_known_good',
  LATEST_ATTEMPT_FAILED: 'open.uncertainty.latest_attempt_failed',
  LATEST_ATTEMPT_UNSAFE: 'open.uncertainty.latest_attempt_unsafe',
  SUSPECT_PARTIAL_UPSTREAM: 'open.uncertainty.suspect_partial_upstream',
  STALE_CATALOG_RACE: 'open.uncertainty.stale_catalog_race',
  CATALOG_VERSION_UNAVAILABLE: 'open.uncertainty.catalog_version_unavailable',
} as const satisfies Readonly<Record<OpenUncertaintyReason, MessageKey>>;

export const refreshClassificationMessageKeys = {
  IN_FLIGHT: 'open.refresh.in_flight',
  VALID_APPLIED: 'open.refresh.valid_applied',
  VALID_EMPTY_NO_ROWS: 'open.refresh.valid_empty',
  UNSAFE_EMPTY: 'open.refresh.unsafe_empty',
  UNSAFE_ZERO_INTERSECTION: 'open.refresh.unsafe_zero_intersection',
  SUSPECT_PARTIAL_SNAPSHOT: 'open.refresh.suspect_partial_snapshot',
  STALE_CATALOG_RACE: 'open.refresh.stale_catalog_race',
  FAILED: 'open.refresh.failed',
} as const satisfies Readonly<Record<OpenRefreshClassification, MessageKey>>;

export const schedulerLaneMessageKeys = {
  GENERAL: 'open.lane.general',
  ACTIVE_WATCH: 'open.lane.active_watch',
  FIRST_LOAD: 'open.lane.first_load',
  MANUAL_REFRESH: 'open.lane.manual_refresh',
  CATALOG_RACE_RECHECK: 'open.lane.catalog_race_recheck',
} as const satisfies Readonly<Record<OpenSchedulerLane, MessageKey>>;

export const circuitStateMessageKeys = {
  CLOSED: 'open.circuit.closed',
  RETRY_AFTER: 'open.circuit.retry_after',
  FATAL_DIAGNOSTIC: 'open.circuit.fatal_diagnostic',
} as const satisfies Readonly<Record<OpenCircuitState, MessageKey>>;

export const watchNotificationMessageKeys = {
  ONE_SHOT: 'watch.notification.one_shot',
  CONTINUOUS: 'watch.notification.continuous',
} as const satisfies Readonly<Record<WatchNotificationMode, MessageKey>>;

export const episodeStateMessageKeys = {
  UNACKNOWLEDGED: 'watch.episode.unacknowledged',
  ACKNOWLEDGED: 'watch.episode.acknowledged',
  TIMED_OUT: 'watch.episode.timed_out',
  CLOSED: 'watch.episode.closed',
} as const satisfies Readonly<Record<OpenEpisodeState, MessageKey>>;

export const filterSerializationIssueMessageKeys = {
  INVALID_AVAILABILITY: 'filter.validation.invalid_availability',
  INVALID_CREDIT_RANGE: 'filter.validation.invalid_credit_range',
  INVALID_SECTION_INDEX: 'filter.validation.invalid_section_index',
  INVALID_TEXT: 'filter.validation.invalid_text',
  TERM_REQUIRED: 'filter.validation.term_required',
  INVALID_PAGE: 'filter.validation.invalid_page',
  INVALID_TOKEN: 'filter.validation.invalid_token',
  TOO_MANY_VALUES: 'filter.validation.too_many_values',
} as const satisfies Readonly<Record<FilterSerializationIssue, MessageKey>>;

const filterOptionMessageKeys: Readonly<Record<string, MessageKey>> = {
  ...weekdayMessageKeys,
  ...modalityMessageKeys,
  ...synchronicityMessageKeys,
  ...openStateMessageKeys,
  ANY: 'filter.option.any',
  ALL: 'filter.option.all',
  HAS: 'filter.option.has_prerequisite',
  NONE_REPORTED: 'filter.option.none_reported',
  REQUIRED: 'filter.option.required',
  NOT_REQUIRED: 'filter.option.not_required',
  ANY_MEETING: 'filter.option.any_meeting',
  ALL_REQUIRED_MEETINGS: 'filter.option.all_required_meetings',
};

export function filterOptionMessageKey(value: string): MessageKey | undefined {
  return filterOptionMessageKeys[value];
}

export function deterministicTermLabel(term: string, i18n: BcspI18nRuntime): string {
  const match = /^([0179])(\d{4})$/u.exec(term);
  const season = match?.[1];
  const year = match?.[2];
  if (season === undefined || year === undefined) return term;
  const key = season === '0' ? 'scope.term_winter'
    : season === '1' ? 'scope.term_spring'
      : season === '7' ? 'scope.term_summer'
        : 'scope.term_fall';
  return i18n.t(key, { year });
}

export const stopReasons = {
  USER_REQUESTED: 'watch.reason.requested', CONNECTION_CLOSED: 'watch.reason.closed',
  HEARTBEAT_TIMEOUT: 'watch.reason.timeout', SERVICE_STOPPING: 'watch.reason.service_stopping',
  UNSUPPORTED_TARGET: 'watch.unsupported_target_detail', TERM_OUT_OF_RANGE: 'watch.term_out_of_range_detail',
} as const satisfies Record<WatchStoppedV1['reason'], MessageKey>;

export const startReasons = {
  MAX_ACTIVE_WATCHES: 'watch.reason.max_active', ALREADY_ACTIVE: 'watch.reason.already_active',
  SECTION_NOT_FOUND: 'watch.reason.missing', TARGET_UNAVAILABLE: 'watch.reason.unavailable',
  UNSUPPORTED_TARGET: 'watch.unsupported_target_detail', TERM_OUT_OF_RANGE: 'watch.term_out_of_range_detail',
  CONNECTION_CLOSING: 'watch.reason.closing',
} as const satisfies Record<WatchStartRejectionReason, MessageKey>;

export function watchReasonText(i18n: BcspI18nRuntime, messages: Readonly<Record<string, MessageKey>>, reason?: string): string {
  const key = reason && Object.hasOwn(messages, reason) ? messages[reason] : undefined;
  return i18n.t(key ?? 'watch.reason.unspecified');
}

export function describeTermStatus(status: ServiceStatusV2 | null, term: string, i18n: BcspI18nRuntime) {
  const targets = status?.targets.filter((entry) => entry.target.term === term) ?? [];
  const summary = status?.automaticTermSummaries.find((entry) => entry.term === term);
  const total = summary?.totalTargetCount ?? Math.max(3, targets.length);
  const ready = summary?.readyTargetCount ?? targets.filter((target) => target.usable).length;
  const issues = status?.issues.filter((issue) => issue.target?.term === term) ?? [];
  const active = status?.operations.some((operation) => operation.target.term === term)
    || targets.some((target) => target.workState === 'QUEUED' || target.workState === 'RUNNING');
  const retrying = targets.some((target) => target.nextRetryAt !== null)
    || issues.some((issue) => issue.retryAt !== null);
  const terminal = targets.some((target) => target.error !== null && target.nextRetryAt === null
    && target.workState !== 'QUEUED' && target.workState !== 'RUNNING') || issues.some((issue) => issue.retryAt === null);
  const readiness = ready === 0 ? 'none' : ready < total ? 'partial' : 'ready';
  const attempted = active || retrying || terminal || targets.some((target) => target.snapshotAvailability !== 'UNREQUESTED');
  const label = total === 0 ? i18n.t('scope.term_no_targets') : readiness === 'none' && attempted ? i18n.t('scope.term_no_ready')
    : i18n.t(`scope.term_readiness_${readiness}`);
  const activity = [active && i18n.t('scope.term_state_active'), retrying && i18n.t('scope.term_state_retry'),
    terminal && i18n.t('scope.term_state_terminal')].filter(Boolean).join(' · ');
  return { ready, total, readiness, label, activity, active, retrying, terminal };
}
