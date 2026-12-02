import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';

import { ActionButton, StatePanel } from '../design-system';
import { isMessageKey, type MessageKey } from '../i18n/contract';
import { deterministicTermLabel, filterSerializationIssueMessageKeys } from '../i18n/presenter';
import { useBcspI18n } from '../i18n/runtime';
import {
  FilterSerializationError,
  ProductClientError,
  coerceFilterStateV2,
  createCourseQueryRequestV1,
  createNeutralFilterState,
  isServiceStatusV2,
  isSearchDataReady,
  serializeFilterRequestV1,
  toFilterRequestV1,
  type ApiErrorCode,
  type ApiErrorDetail,
  type CourseDetailResponseV1,
  type CourseGroupKey,
  type CourseQueryRequestV1,
  type DynamicFilterInvalidValueV3,
  type FilterFieldId,
  type FilterSerializationIssue,
  type FilterOptionsFieldV2,
  type FilterStateV1,
  type ProductRuntimePort,
  type SectionDetailResponseV1,
  type SectionKey,
  type ServiceStatus,
} from '../product';
import type { ShellDataState } from '../shell';
import { RouterLink, courseGroupIdentity, sectionHref, useAppRouter } from '../routing';
import { FilterPanel } from './filters';
import {
  SearchSessionProvider,
  type SearchScope,
  useOptionalSearchSession,
  useSearchSession,
} from './SearchSession';
import {
  QueryScopeControl,
  type QueryScopeUnavailableActionRenderer,
} from './QueryScopeControl';
import {
  ChangedFiltersNotice,
  CourseDetailView,
  CourseResultsView,
  SectionDetailView,
} from './results';
import { SearchWorkspaceStyles } from './searchStyles';
import { EmptyResultDiagnosis } from './EmptyResultDiagnosis';
import {
  relaxFilters,
  useEmptyResultDiagnosis,
  type Relaxation,
} from './useEmptyResultDiagnosis';

type QueryState =
  | { readonly kind: 'IDLE' }
  | { readonly kind: 'LOADING' }
  | {
    readonly kind: 'VALIDATION_ERROR';
    readonly issue: FilterSerializationIssue;
  }
  | {
    /** The server rejected a dictionary value (INVALID_FILTER_OPTION), e.g. a
     * restored value that no longer exists in the current catalog. */
    readonly kind: 'INVALID_OPTION';
    readonly invalidValues: readonly DynamicFilterInvalidValueV3[];
  }
  | {
    readonly kind: 'ERROR';
    readonly failure: RequestFailure;
    /** Null only when the failure came before a request existed. */
    readonly retry: SearchRetry | null;
  }
  | { readonly kind: 'NOT_READY' }
  | { readonly kind: 'COURSES' };

/** What a failed product request lets a panel say and when it may be retried. */
interface RequestFailure {
  /** The API error code, when the response carried an error envelope. */
  readonly code: ApiErrorCode | null;
  /** The envelope's message key, kept only when the shared catalog has it. */
  readonly messageKey: MessageKey | null;
  /**
   * monotonicNow() milliseconds before which Retry stays disabled (RATE_LIMITED with
   * RETRY_AFTER_SECONDS). Setting the wall clock back cannot stretch the wait.
   */
  readonly retryAt: number | null;
}

/** The submitted request that failed and the definition it was built from. */
interface SearchRetry {
  readonly definition: FilterStateV1;
  readonly request: CourseQueryRequestV1;
}

type CourseDetailState =
  | { readonly kind: 'CLOSED' }
  | { readonly kind: 'LOADING' }
  | { readonly kind: 'ERROR'; readonly failure: RequestFailure; readonly key: CourseGroupKey }
  | { readonly kind: 'READY'; readonly response: CourseDetailResponseV1 };

type SectionDetailState =
  | { readonly kind: 'LOADING' }
  /** `failure` is null when the address itself is malformed and no request was made. */
  | { readonly kind: 'ERROR'; readonly failure: RequestFailure | null }
  | { readonly kind: 'READY'; readonly response: SectionDetailResponseV1 };

interface CourseDetailReturnTarget {
  readonly element: HTMLElement | null;
  readonly key: CourseGroupKey;
}

type PendingSearchFocus = 'OUTPUT' | 'COURSE_TRIGGER' | null;

type ScopeValidationState =
  | 'PENDING'
  | 'ERROR'
  | { readonly invalidValues: readonly DynamicFilterInvalidValueV3[]; readonly kind: 'INVALID' }
  | null;

export interface SearchWorkspaceProps {
  readonly initialFilters?: FilterStateV1 | undefined;
  readonly onFiltersChange?: ((filters: FilterStateV1) => void) | undefined;
  readonly renderUnavailableScopeAction?: QueryScopeUnavailableActionRenderer | undefined;
  readonly runtime: ProductRuntimePort;
  readonly serviceStatus?: ServiceStatus | null | undefined;
  readonly shellState: Extract<ShellDataState, { status: 'READY' }>;
}

function initialTerm(
  _shellState: Extract<ShellDataState, { status: 'READY' }>,
  serviceStatus: ServiceStatus | null | undefined,
): string | null {
  if (serviceStatus !== null && serviceStatus !== undefined && isServiceStatusV2(serviceStatus)) {
    return serviceStatus.termWindow.currentTerm;
  }
  return null;
}

interface InitialSession {
  readonly applied: SearchScope | null;
  readonly candidate: SearchScope;
  readonly filters: FilterStateV1;
}

/**
 * Resolves the session a returning user starts from. A stored term is
 * selected only when a V2 status confirms it is visible; a stored term+campus
 * scope is adopted as the applied scope only when every stored campus target
 * is usable right now (otherwise it stays pending with no auto-selected
 * campus, exactly like a first visit).
 */
function resolveInitialSession(
  shellState: Extract<ShellDataState, { status: 'READY' }>,
  serviceStatus: ServiceStatus | null | undefined,
  initialFilters?: FilterStateV1,
): InitialSession {
  const stored = initialFilters === undefined
    ? null
    : coerceFilterStateV2(initialFilters, initialFilters.term);
  const storedTermVisible = stored !== null
    && stored.term !== null
    && serviceStatus !== null
    && serviceStatus !== undefined
    && isServiceStatusV2(serviceStatus)
    && serviceStatus.termWindow.visibleTerms.some(({ term }) => term === stored.term);
  const term = storedTermVisible ? stored.term : initialTerm(shellState, serviceStatus);
  const storedScope = stored !== null && storedTermVisible && stored.campuses.length > 0
    ? { campuses: stored.campuses, term: stored.term }
    : null;
  if (storedScope !== null && stored !== null && isSearchDataReady(serviceStatus, storedScope)) {
    return {
      applied: storedScope,
      candidate: storedScope,
      filters: { ...stored, term: storedScope.term },
    };
  }
  return {
    applied: null,
    candidate: { campuses: [], term },
    filters: { ...(stored ?? createNeutralFilterState(term)), campuses: [], term },
  };
}

/** Canonical comparison so a persisted round-trip (sorted, uppercased values)
 * is not mistaken for an external scope change. */
function sameFilterDefinition(left: FilterStateV1, right: FilterStateV1 | null): boolean {
  if (right === null) return false;
  try {
    return serializeFilterRequestV1(left) === serializeFilterRequestV1(right);
  } catch (error) {
    if (error instanceof FilterSerializationError) {
      return JSON.stringify(left) === JSON.stringify(right);
    }
    throw error;
  }
}

function effectiveFilters(filters: FilterStateV1): FilterStateV1 {
  return {
    ...filters,
    core: filters.core.codes.length ? filters.core : { codes: [], mode: 'ANY' },
    meetingLocations: filters.meetingLocations.locations.length ? filters.meetingLocations : { locations: [], mode: 'ANY_MEETING' },
    includeIncomplete: {
      prerequisite: filters.prerequisite !== 'ANY' && filters.includeIncomplete.prerequisite,
      modality: filters.modalities.length > 0 && filters.includeIncomplete.modality,
      synchronicity: filters.synchronicities.length > 0 && filters.includeIncomplete.synchronicity,
    },
  };
}

const TARGET_BOUND_FIELDS: readonly { readonly stableId: FilterFieldId; readonly values: (filters: FilterStateV1) => readonly string[] }[] = [
  { stableId: 'FLT-C03', values: (filters) => filters.subjects },
  { stableId: 'FLT-C04', values: (filters) => filters.keywords },
  { stableId: 'FLT-C05', values: (filters) => filters.courseNumberBands.map(String) },
  { stableId: 'FLT-C06', values: (filters) => filters.levels },
  { stableId: 'FLT-C08', values: (filters) => filters.core.codes },
  { stableId: 'FLT-S05', values: (filters) => filters.instructors },
  { stableId: 'FLT-S07', values: (filters) => filters.meetingLocations.locations },
  { stableId: 'FLT-S09', values: (filters) => filters.examCodes },
];

/** Attributes an INVALID_FILTER_OPTION rejection to fields: the error details
 * when the server names them, otherwise every active target-bound field of the
 * submitted definition. */
function invalidOptionValues(
  details: readonly ApiErrorDetail[],
  filters: FilterStateV1,
): DynamicFilterInvalidValueV3[] {
  const named = new Set(details
    .flatMap((detail) => (detail.kind === 'INVALID_FIELD' ? [detail.field] : [])));
  const candidates = TARGET_BOUND_FIELDS
    .filter(({ stableId }) => named.size === 0 || named.has(stableId));
  return candidates.flatMap(({ stableId, values }) =>
    values(filters).map((value) => ({ field: stableId, value })));
}

function filtersForScope(filters: FilterStateV1, scope: SearchScope): FilterStateV1 {
  const changed = filters.term !== scope.term
    || filters.campuses.length !== scope.campuses.length
    || filters.campuses.some((campus, index) => campus !== scope.campuses[index]);
  if (!changed) return filters;
  return {
    ...filters,
    campuses: [...scope.campuses],
    term: scope.term,
  };
}

interface ScopeFilterRevalidation {
  readonly filters: FilterStateV1;
  readonly invalidValues: readonly DynamicFilterInvalidValueV3[];
}

async function revalidateScopeFilters(
  filters: FilterStateV1,
  scope: SearchScope,
  runtime: ProductRuntimePort,
  signal: AbortSignal,
): Promise<ScopeFilterRevalidation> {
  if (scope.term === null) throw new Error('A term is required before applying a scope.');
  const scoped = filtersForScope(filters, scope);
  const response = await runtime.product.validateDynamicFilters({
    filters: toFilterRequestV1(scoped),
  }, signal);
  return {
    filters: scoped,
    invalidValues: response.invalidValues,
  };
}

/** Number of active conditions besides the term/campus range: the fields the
 * rail shows as removable chips (mirrors FilterPanel's field summaries). */
function activeConditionCount(filters: FilterStateV1): number {
  return [
    filters.subjects.length > 0,
    filters.keywords.length > 0,
    filters.courseNumberBands.length > 0,
    filters.levels.length > 0,
    filters.credits !== null,
    filters.core.codes.length > 0,
    filters.prerequisite !== 'ANY',
    filters.sectionIndexes.length > 0,
    filters.openStatuses.length > 0,
    filters.modalities.length > 0,
    filters.synchronicities.length > 0,
    filters.instructors.length > 0,
    filters.availability.length > 0,
    filters.meetingLocations.locations.length > 0,
    filters.examCodes.length > 0,
    filters.permission !== 'ANY',
  ].filter(Boolean).length;
}

/** True when keyboard input belongs to the focused element (text entry, select,
 * contenteditable), so the "/" shortcut must not steal it. */
function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.isContentEditable) return true;
  const tag = target.tagName;
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
}

function parseSectionRoute(pathname: string): SectionKey | null | 'INVALID' {
  if (!pathname.startsWith('/sections/')) return null;
  const segments = pathname.split('/');
  if (segments.length !== 5 || segments[0] !== '' || segments[1] !== 'sections') return 'INVALID';
  try {
    const [term, campus, index] = segments.slice(2).map((segment) => decodeURIComponent(segment));
    const safeIdentity = /^[A-Za-z0-9_-]{1,64}$/u;
    if (
      term === undefined
      || campus === undefined
      || index === undefined
      || !safeIdentity.test(term)
      || !safeIdentity.test(campus)
      || !/^\d{5}$/u.test(index)
    ) {
      return 'INVALID';
    }
    return { term, campus, index };
  } catch {
    return 'INVALID';
  }
}

/** The wait a RETRY_AFTER_SECONDS detail names, in whole seconds (0 when none). */
function retryAfterSeconds(details: readonly ApiErrorDetail[]): number {
  for (const detail of details) {
    // The envelope check guarantees an array, not the shape of each entry.
    if (typeof detail !== 'object' || detail === null) continue;
    if (detail.kind === 'RETRY_AFTER_SECONDS' && Number.isFinite(detail.seconds) && detail.seconds > 0) {
      return Math.ceil(detail.seconds);
    }
  }
  return 0;
}

/** Milliseconds on the page's monotonic clock, which the wall clock cannot set back. */
function monotonicNow(): number {
  return globalThis.performance.now();
}

function requestFailure(error: unknown): RequestFailure {
  const body = error instanceof ProductClientError ? error.apiError?.error : undefined;
  if (body === undefined) return { code: null, messageKey: null, retryAt: null };
  const waitSeconds = body.code === 'RATE_LIMITED' ? retryAfterSeconds(body.details) : 0;
  return {
    code: body.code,
    messageKey: isMessageKey(body.messageKey) ? body.messageKey : null,
    retryAt: waitSeconds > 0 ? monotonicNow() + waitSeconds * 1000 : null,
  };
}

/**
 * Section route failure text. Only a malformed address (`failure` null: no request
 * was made) says the address is invalid. A failed request names the two Section
 * identity codes, else its catalog message key, else the generic error.internal.
 */
function sectionFailureMessageKey(failure: RequestFailure | null): MessageKey {
  if (failure === null) return 'search.direct_route_error';
  if (failure.code === 'SECTION_NOT_FOUND') return 'error.section_not_found';
  if (failure.code === 'INVALID_SECTION_KEY') return 'error.invalid_section_key';
  return failure.messageKey ?? 'error.internal';
}

/** Whole seconds left until `deadline` (monotonicNow() milliseconds), recounted every second. */
function useSecondsUntil(deadline: number | null): number {
  const [now, setNow] = useState(monotonicNow);
  useEffect(() => {
    if (deadline === null) return undefined;
    const timer = setInterval(() => {
      const current = monotonicNow();
      setNow(current);
      if (current >= deadline) clearInterval(timer);
    }, 1000);
    return () => clearInterval(timer);
  }, [deadline]);
  return deadline === null ? 0 : Math.max(0, Math.ceil((deadline - now) / 1000));
}

/**
 * Retry for a failed request. While a RATE_LIMITED wait runs the button is
 * disabled and shows the seconds left; that count is aria-hidden because it
 * changes every second inside an alert, which would otherwise be re-announced.
 */
function RetryAction({
  onRetry,
  retryAt,
}: {
  readonly onRetry: () => void;
  readonly retryAt: number | null;
}) {
  const i18n = useBcspI18n();
  const remaining = useSecondsUntil(retryAt);
  const initialSeconds = useMemo(() => retryAt === null ? 0 : Math.max(0, Math.ceil((retryAt - monotonicNow()) / 1000)), [retryAt]);
  return (
    <ActionButton className="bcsp-search-state__retry" disabled={remaining > 0} onClick={onRetry} tone="accent">
      {i18n.t('action.retry')}
      {retryAt !== null && (
        <span aria-hidden="true" className="bcsp-search-state__countdown"
          data-width-label={i18n.t('search.retry_wait', { seconds: i18n.formatNumber(initialSeconds) })}>
          <span>{remaining > 0 ? i18n.t('search.retry_wait', { seconds: i18n.formatNumber(remaining) }) : ''}</span>
        </span>
      )}
    </ActionButton>
  );
}

function SearchState({
  failure,
  kind,
  scopeApplied = true,
  message,
  onBack,
  onRetry,
}: {
  readonly failure?: RequestFailure | undefined;
  readonly kind: QueryState['kind'];
  readonly scopeApplied?: boolean;
  readonly message?: string | undefined;
  /** Shown for a failed course detail: back to the result list it was opened from. */
  readonly onBack?: (() => void) | undefined;
  readonly onRetry?: (() => void) | undefined;
}) {
  const { t } = useBcspI18n();
  if (kind === 'COURSES') return null;
  if (kind === 'IDLE') {
    return (
      <StatePanel
        detail={t(scopeApplied ? 'search.start_body' : 'filter.apply_scope_detail')}
        heading={t('search.start_title')}
        kind="empty"
      />
    );
  }
  const statePanel = (
    state: 'loading' | 'empty' | 'error',
    heading: string,
    detail: string,
    actions?: ReactNode,
  ) => (
    <section
      aria-busy={state === 'loading' || undefined}
      aria-live={state === 'error' ? 'assertive' : 'polite'}
      className={`bcsp-search-state bcsp-search-state--${state}`}
      data-search-state={state}
      role={state === 'error' ? 'alert' : 'status'}
    >
      <span aria-hidden="true" className="bcsp-search-state__marker">
        {state === 'loading' ? '' : state === 'error' ? '!' : '–'}
      </span>
      <span className="bcsp-search-state__copy">
        <h4>{heading}</h4>
        <span>{detail}</span>
      </span>
      {actions === undefined ? null : <div className="bcsp-search-state__actions">{actions}</div>}
    </section>
  );
  if (kind === 'LOADING') {
    return statePanel('loading', t('search.loading_title'), t('search.loading_body'));
  }
  if (kind === 'VALIDATION_ERROR' || kind === 'INVALID_OPTION') {
    return statePanel('error', t('search.validation_title'), message ?? t('search.validation_body'));
  }
  if (kind === 'ERROR') {
    return statePanel(
      'error',
      t('search.error_title'),
      t(failure?.messageKey ?? 'search.error_body'),
      onBack === undefined && onRetry === undefined ? undefined : (
        <>
          {onBack === undefined ? null : (
            <ActionButton onClick={onBack}>{t('search.back_to_results')}</ActionButton>
          )}
          {onRetry === undefined ? null : (
            <RetryAction onRetry={onRetry} retryAt={failure?.retryAt ?? null} />
          )}
        </>
      ),
    );
  }
  if (kind === 'NOT_READY') {
    return statePanel('loading', t('app.loading_title'), t('service.search_not_ready'));
  }
  return null;
}

function EmptySearchState() {
  const { t } = useBcspI18n();
  return (
    <section aria-live="polite" className="bcsp-search-state bcsp-search-state--empty" data-search-state="empty" role="status">
      <span aria-hidden="true" className="bcsp-search-state__marker">–</span>
      <span className="bcsp-search-state__copy">
        <h4>{t('search.empty_title')}</h4>
        <span>{t('search.empty_body')}</span>
      </span>
    </section>
  );
}

function DirectSectionRoute({
  runtime,
  sectionKey,
}: {
  readonly runtime: ProductRuntimePort;
  readonly sectionKey: SectionKey | 'INVALID';
}) {
  const i18n = useBcspI18n();
  const { t } = i18n;
  const { navigate, returnTo } = useAppRouter();
  const [state, setState] = useState<SectionDetailState>(() =>
    sectionKey === 'INVALID' ? { kind: 'ERROR', failure: null } : { kind: 'LOADING' },
  );
  // Retry re-runs the request effect for the same Section.
  const [attempt, setAttempt] = useState(0);
  // Retry's own panel gives way to the loading panel, which drops keyboard focus to
  // <body>. Once the retried request settles, focus that is still lost moves to this
  // route's heading; a control the user moved to in the meantime keeps it.
  const focusAfterRetry = useRef(false);
  const headingRef = useRef<HTMLHeadingElement | null>(null);
  const identity = sectionKey === 'INVALID'
    ? sectionKey
    : `${sectionKey.term}\u0000${sectionKey.campus}\u0000${sectionKey.index}`;

  useEffect(() => {
    if (sectionKey === 'INVALID') {
      setState({ kind: 'ERROR', failure: null });
      return undefined;
    }
    const abort = new AbortController();
    setState({ kind: 'LOADING' });
    void runtime.product.sectionDetail(
      { contractVersion: 3, key: sectionKey },
      abort.signal,
    ).then((response) => {
      if (!abort.signal.aborted) setState({ kind: 'READY', response });
    }).catch((error: unknown) => {
      if (!abort.signal.aborted) setState({ kind: 'ERROR', failure: requestFailure(error) });
    });
    return () => abort.abort();
  }, [attempt, identity, runtime]);

  useEffect(() => {
    // Another Section address is not the request that was retried.
    focusAfterRetry.current = false;
  }, [identity]);

  useEffect(() => {
    if (state.kind === 'LOADING' || !focusAfterRetry.current) return;
    focusAfterRetry.current = false;
    const active = globalThis.document?.activeElement ?? null;
    if (active !== null && active !== globalThis.document?.body && active.isConnected) return;
    headingRef.current?.focus({ preventScroll: true });
  }, [state.kind]);

  return (
    <div className="bcsp-search-workspace" data-detail-route="true">
      <SearchWorkspaceStyles />
      <section className="bcsp-search-workspace__results">
        <div className="bcsp-search-workspace__detail-actions">
          {/* Entered from the course results, this steps back to them (no new entry,
              scroll restored); opened directly, it navigates to /. */}
          <RouterLink className="bcsp-search-workspace__back" returning to="/">
            <span aria-hidden="true">←</span> {t('search.back_to_courses')}
          </RouterLink>
          {sectionKey === 'INVALID' ? null : (
            <p className="bcsp-search-workspace__route-meta">
              {deterministicTermLabel(sectionKey.term, i18n)} · <samp>{sectionKey.campus} · {sectionKey.index}</samp>
            </p>
          )}
        </div>
        {/* Focus target after Retry, like #bcsp-search-results-title in the Course workspace. */}
        <h3 className="bcsp-visually-hidden" ref={headingRef} tabIndex={-1}>
          {t('search.section_detail_title')}
        </h3>
        {state.kind === 'LOADING' ? (
          <div className="bcsp-search-workspace__state">
            <StatePanel detail={t('search.loading_body')} heading={t('search.section_detail_title')} kind="loading" />
          </div>
        ) : state.kind === 'ERROR' ? (
          <div className="bcsp-search-workspace__state">
            <StatePanel
              action={(
                <>
                  <ActionButton
                    onClick={() => returnTo('/')}
                    tone="default"
                  >
                    {t('action.back')}
                  </ActionButton>
                  {state.failure === null ? null : (
                    <RetryAction
                      onRetry={() => {
                        focusAfterRetry.current = true;
                        setAttempt((count) => count + 1);
                      }}
                      retryAt={state.failure.retryAt}
                    />
                  )}
                </>
              )}
              detail={t(sectionFailureMessageKey(state.failure))}
              heading={t('search.section_detail_title')}
              kind="error"
            />
          </div>
        ) : (
          <SectionDetailView
            onSectionNavigate={(key) => navigate(sectionHref(key))}
            response={state.response}
            sectionHref={sectionHref}
          />
        )}
      </section>
    </div>
  );
}

function SearchWorkspaceController({
  initialFilters,
  onFiltersChange,
  renderUnavailableScopeAction,
  runtime,
  serviceStatus,
  shellState,
}: SearchWorkspaceProps) {
  const i18n = useBcspI18n();
  const filterFormId = useId();
  const { navigate, pathname, courseEntry, isCurrentCourse, openCourseEntry, closeCourseEntry, clearCourseEntry } = useAppRouter();
  const session = useSearchSession();
  const directSection = useMemo(() => parseSectionRoute(pathname), [pathname]);
  const resolvedSession = useMemo(
    () => resolveInitialSession(shellState, serviceStatus, initialFilters),
    [initialFilters, serviceStatus, shellState],
  );
  const filters = session.state.draftFilters ?? resolvedSession.filters;
  const candidateScope = session.state.candidateScope ?? resolvedSession.candidate;
  const appliedScope = session.state.appliedScope;
  const [query, setQuery] = useState<QueryState>({ kind: 'IDLE' });
  const [courseDetail, setCourseDetail] = useState<CourseDetailState>({ kind: 'CLOSED' });
  const searchAbort = useRef<AbortController | null>(null);
  const detailAbort = useRef<AbortController | null>(null);
  const scopeApplyAbort = useRef<AbortController | null>(null);
  const filtersRef = useRef<HTMLElement | null>(null);
  const workspaceRef = useRef<HTMLDivElement | null>(null);
  const submitSlotRef = useRef<HTMLDivElement | null>(null);
  // The Search cell renders inline for the first commit and moves into the
  // sticky rail footer once the slot element exists (spec 0 #5, 7 #6).
  const [searchSlot, setSearchSlot] = useState<HTMLDivElement | null>(null);
  const resultsRef = useRef<HTMLElement | null>(null);
  const resultsHeadingRef = useRef<HTMLHeadingElement | null>(null);
  const pendingFocus = useRef<PendingSearchFocus>(null);
  const previousCourseEntry = useRef<typeof courseEntry>(null);
  const detailScroll = useRef<{ top: number; appliedAt: number | null } | null>(null);
  const listScroll = useRef<number | null>(null);
  const courseDetailReturnTarget = useRef<CourseDetailReturnTarget | null>(null);
  const externalFiltersSignature = useRef<string | null>(null);
  const observedInitialFilters = useRef(false);
  const [externalScopeRejected, setExternalScopeRejected] = useState(false);
  const [scopeValidation, setScopeValidation] = useState<ScopeValidationState>(null);
  const invalidateScopeBoundWork = useCallback(() => {
    searchAbort.current?.abort();
    searchAbort.current = null;
    detailAbort.current?.abort();
    detailAbort.current = null;
    scopeApplyAbort.current?.abort();
    scopeApplyAbort.current = null;
    pendingFocus.current = null;
    courseDetailReturnTarget.current = null;
    previousCourseEntry.current = null;
    clearCourseEntry();
  }, [clearCourseEntry]);
  const searchDataReady = isSearchDataReady(serviceStatus, appliedScope ?? undefined);
  const searchAvailable = searchDataReady
    && appliedScope !== null;
  const previousSearchAvailable = useRef(searchAvailable);

  useEffect(() => () => {
    searchAbort.current?.abort();
    detailAbort.current?.abort();
    scopeApplyAbort.current?.abort();
  }, []);

  useLayoutEffect(() => {
    const filtersElement = filtersRef.current;
    if (filtersElement === null) return;
    filtersElement.scrollTop = session.restoreFilterScrollTop();
  }, [session.restoreFilterScrollTop]);

  useLayoutEffect(() => {
    const workspace = workspaceRef.current;
    const rail = filtersRef.current;
    if (workspace === null || rail === null || workspace.closest('[hidden]')) return;

    const measure = () => {
      if (workspace.closest('[hidden]')) return;
      const stickyTop = Number.parseFloat(window.getComputedStyle(rail).top);
      if (!Number.isFinite(stickyTop)) {
        workspace.style.removeProperty('--bcsp-rail-offset');
        return;
      }
      const documentTop = workspace.getBoundingClientRect().top + window.scrollY;
      workspace.style.setProperty('--bcsp-rail-offset', `${Math.max(0, Math.ceil(documentTop - stickyTop))}px`);
    };
    // The shell and readiness region publish their measured sticky heights on the root,
    // including when the readiness region mounts or disappears.
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(measure);
    const heading = workspace.closest('.bcsp-workspace')?.querySelector('.bcsp-workspace__heading');
    if (heading) observer?.observe(heading);
    const offsets = new MutationObserver(measure);
    offsets.observe(document.documentElement, { attributeFilter: ['style'] });
    window.addEventListener('resize', measure);
    measure();
    return () => {
      observer?.disconnect();
      offsets.disconnect();
      window.removeEventListener('resize', measure);
    };
  }, [pathname]);

  useLayoutEffect(() => {
    setSearchSlot(submitSlotRef.current);
  }, []);

  useEffect(() => {
    if (directSection !== null) return undefined;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== '/' || event.altKey || event.ctrlKey || event.metaKey || event.defaultPrevented) return;
      if (isEditableTarget(event.target)) return;
      const rail = filtersRef.current;
      if (rail === null) return;
      const first = [...rail.querySelectorAll<HTMLInputElement | HTMLSelectElement>('input, select')]
        .find((control) => !control.disabled && control.closest('fieldset:disabled') === null);
      if (first === undefined) return;
      event.preventDefault();
      first.focus();
    };
    document.addEventListener('keydown', onKeyDown);
    return () => document.removeEventListener('keydown', onKeyDown);
  }, [directSection]);

  useEffect(() => {
    session.initializeScope(
      resolvedSession.candidate,
      resolvedSession.applied,
      resolvedSession.filters,
    );
  }, [resolvedSession, session.initializeScope]);

  useEffect(() => {
    const signature = initialFilters === undefined ? null : JSON.stringify(initialFilters);
    if (!observedInitialFilters.current) {
      observedInitialFilters.current = true;
      externalFiltersSignature.current = signature;
      return;
    }
    if (signature === externalFiltersSignature.current || initialFilters === undefined) return;
    if (serviceStatus === null || serviceStatus === undefined) return;
    externalFiltersSignature.current = signature;
    const next = coerceFilterStateV2(initialFilters, initialFilters.term);
    // A stored value without campuses is neutral state, not a scope definition.
    if (next.campuses.length === 0) return;
    if (sameFilterDefinition(next, session.state.draftFilters)) return;
    const scope = { campuses: next.campuses, term: next.term };
    if (!isSearchDataReady(serviceStatus, scope)) {
      setExternalScopeRejected(true);
      return;
    }
    invalidateScopeBoundWork();
    setExternalScopeRejected(false);
    session.applyScope(scope, next);
    setQuery({ kind: 'IDLE' });
    setCourseDetail({ kind: 'CLOSED' });
  }, [
    initialFilters,
    invalidateScopeBoundWork,
    serviceStatus,
    session.applyScope,
    session.state.draftFilters,
  ]);

  useEffect(() => {
    const becameAvailable = !previousSearchAvailable.current && searchAvailable;
    previousSearchAvailable.current = searchAvailable;
    if (query.kind === 'NOT_READY' && becameAvailable) setQuery({ kind: 'IDLE' });
  }, [query.kind, searchAvailable]);

  useEffect(() => {
    if (pendingFocus.current === null) return;
    if (query.kind === 'LOADING' || courseDetail.kind === 'LOADING') return;
    if (query.kind === 'VALIDATION_ERROR' || query.kind === 'INVALID_OPTION') {
      pendingFocus.current = null;
      return;
    }
    const results = resultsRef.current;
    if (results === null) return;
    if (pendingFocus.current === 'COURSE_TRIGGER') {
      const returnTarget = courseDetailReturnTarget.current;
      const resultButtons = [...results.querySelectorAll<HTMLElement>('.search-results__button')];
      const key = returnTarget ? courseGroupIdentity(returnTarget.key) : null;
      const original = returnTarget?.element;
      const restored = original?.isConnected && original.dataset.courseKey === key
        ? original : resultButtons.find((button) => button.dataset.courseKey === key);
      pendingFocus.current = null;
      if (restored) {
        restored.focus({ preventScroll: true });
        if (listScroll.current !== null) {
          globalThis.scrollTo?.({ left: 0, top: listScroll.current, behavior: 'auto' });
          listScroll.current = null;
        } else restored.scrollIntoView?.({ behavior: 'auto', block: 'nearest' });
        return;
      }
    }
    pendingFocus.current = null;
    resultsHeadingRef.current?.focus({ preventScroll: true });
    results.scrollIntoView?.({ behavior: 'auto', block: 'start' });
  }, [courseDetail.kind, query.kind]);

  /** Submits one Course query. `buildRequest` runs inside the try so a filter
   * serialization failure lands in the same validation path as before. */
  const executeSearch = useCallback(async (
    buildRequest: () => CourseQueryRequestV1,
    definition: FilterStateV1,
  ) => {
    searchAbort.current?.abort();
    detailAbort.current?.abort();
    const abort = new AbortController();
    searchAbort.current = abort;
    previousCourseEntry.current = null;
    clearCourseEntry();
    pendingFocus.current = 'OUTPUT';
    setCourseDetail({ kind: 'CLOSED' });
    setQuery({ kind: 'LOADING' });
    let request: CourseQueryRequestV1 | null = null;
    try {
      request = buildRequest();
      session.recordSubmission(request);
      let response = await runtime.product.searchCourses(request, abort.signal);
      while (!abort.signal.aborted && searchAbort.current === abort && response.page.total > 0 && !response.items.length) {
        const lastPage = Math.ceil(response.page.total / request.page.pageSize);
        // Only retry a strictly lower valid page. The total can shrink again in flight.
        if (lastPage < 1 || lastPage >= request.page.page) break;
        request = { ...request, page: { ...request.page, page: lastPage } };
        session.recordSubmission(request);
        response = await runtime.product.searchCourses(request, abort.signal);
      }
      if (!abort.signal.aborted && searchAbort.current === abort) {
        session.recordSuccess(request, response);
        setQuery({ kind: 'COURSES' });
      }
    } catch (error) {
      if (abort.signal.aborted || searchAbort.current !== abort) return;
      const code = error instanceof ProductClientError ? error.apiError?.error.code : undefined;
      setQuery(error instanceof FilterSerializationError
        ? { kind: 'VALIDATION_ERROR', issue: error.issue }
        : code === 'CATALOG_NOT_READY' || code === 'SEARCH_DATA_NOT_READY'
          ? { kind: 'NOT_READY' }
          : code === 'INVALID_FILTER_OPTION' && error instanceof ProductClientError
            ? {
              kind: 'INVALID_OPTION',
              invalidValues: invalidOptionValues(error.apiError?.error.details ?? [], definition),
            }
            : {
              kind: 'ERROR',
              failure: requestFailure(error),
              retry: request === null ? null : { definition, request },
            });
    } finally {
      if (searchAbort.current === abort) searchAbort.current = null;
    }
  }, [clearCourseEntry, runtime, session.recordSubmission, session.recordSuccess]);

  const runSearch = useCallback(async (
    page = 1,
    fromSuccessfulRequest = false,
    overrideFilters?: FilterStateV1,
  ) => {
    if (fromSuccessfulRequest && searchAbort.current !== null) return;
    if (!searchDataReady || (!fromSuccessfulRequest && !searchAvailable)) {
      setQuery({ kind: 'NOT_READY' });
      return;
    }
    // The `filters` closure is stale right after setDraftFilters, so a
    // relaxation passes the definition it just dispatched.
    const successfulRequest = session.state.lastSuccessfulRequest;
    const definition = fromSuccessfulRequest && successfulRequest ? successfulRequest.filters.values : overrideFilters ?? filters;
    await executeSearch(() => (fromSuccessfulRequest && successfulRequest !== null
      ? {
        ...successfulRequest,
        page: { ...successfulRequest.page, page },
      }
      : createCourseQueryRequestV1(definition, { page, pageSize: 25 })), definition);
  }, [
    executeSearch,
    filters,
    searchAvailable,
    searchDataReady,
    session.state.lastSuccessfulRequest,
  ]);

  /** Retry from the failure panel: the same request that failed, submitted again. */
  const retryFailedSearch = useCallback((retry: SearchRetry) => {
    if (!searchDataReady) {
      setQuery({ kind: 'NOT_READY' });
      return;
    }
    void executeSearch(() => retry.request, retry.definition);
  }, [executeSearch, searchDataReady]);

  /** Fetches course detail for `key`; the return target is left as it is. */
  const loadCourseDetail = useCallback((entry: NonNullable<typeof courseEntry>, restore = false) => {
    if (!isCurrentCourse(entry)) return;
    const key = entry.key;
    detailAbort.current?.abort();
    const abort = new AbortController();
    detailAbort.current = abort;
    pendingFocus.current = restore ? null : 'OUTPUT';
    detailScroll.current = restore && entry.restoreScroll !== null
      ? { top: entry.restoreScroll, appliedAt: null } : null;
    const current = () => !abort.signal.aborted && detailAbort.current === abort && isCurrentCourse(entry);
    setCourseDetail({ kind: 'LOADING' });
    void runtime.product.courseDetail(
      { contractVersion: 3, key },
      abort.signal,
    ).then((response) => {
      if (current()) setCourseDetail({ kind: 'READY', response });
    }).catch((error: unknown) => {
      if (current()) setCourseDetail({ kind: 'ERROR', failure: requestFailure(error), key });
    });
  }, [runtime, isCurrentCourse]);

  useLayoutEffect(() => {
    const position = detailScroll.current;
    if (!position || !courseEntry || !isCurrentCourse(courseEntry)) return;
    if (courseDetail.kind === 'LOADING') {
      window.scrollTo?.({ behavior: 'auto', left: 0, top: position.top });
      position.appliedAt = window.scrollY;
    } else if (courseDetail.kind === 'READY' || courseDetail.kind === 'ERROR') {
      // Retry a scroll clamped by the shorter loading view, unless the reader moved.
      if (window.scrollY !== position.top && (position.appliedAt === null || window.scrollY === position.appliedAt)) {
        window.scrollTo?.({ behavior: 'auto', left: 0, top: position.top });
      }
      detailScroll.current = null;
    }
  }, [courseDetail.kind, courseEntry, isCurrentCourse]);

  const openCourseDetail = useCallback((key: CourseGroupKey) => {
    const results = resultsRef.current;
    const activeElement = globalThis.document?.activeElement;
    const trigger = activeElement instanceof HTMLElement && results?.contains(activeElement) === true
      ? activeElement
      : null;
    courseDetailReturnTarget.current = {
      element: trigger,
      key,
    };
    openCourseEntry(key);
  }, [openCourseEntry]);

  useEffect(() => {
    const previous = previousCourseEntry.current;
    previousCourseEntry.current = courseEntry;
    if (courseEntry !== null) {
      if (courseDetailReturnTarget.current === null || courseGroupIdentity(courseDetailReturnTarget.current.key) !== courseGroupIdentity(courseEntry.key)) {
        courseDetailReturnTarget.current = { key: courseEntry.key, element: null };
      }
      loadCourseDetail(courseEntry, courseEntry.restoreScroll !== null);
    } else if (previous) {
      detailAbort.current?.abort();
      if (workspaceRef.current && !workspaceRef.current.closest('[hidden]')) {
        listScroll.current = previous.listScroll;
        pendingFocus.current = 'COURSE_TRIGGER';
      }
      setCourseDetail({ kind: 'CLOSED' });
    }
  }, [courseEntry, loadCourseDetail, pathname]);

  /** Back to the result list; focus returns to the control that opened the detail. */
  const closeCourseDetail = useCallback(() => {
    closeCourseEntry();
  }, [closeCourseEntry]);

  const optionTerm = appliedScope?.term;
  // Status may announce a version before its prepared dictionaries can be served.
  const optionTargetsKey = JSON.stringify([...(appliedScope?.campuses ?? [])].sort().map((campus) => {
    const versions = [
      serviceStatus?.targets.find(({ target }) => target.term === optionTerm && target.campus === campus)?.catalogContentVersion,
      shellState.discovery.coreCodeDictionaries?.find(({ target }) => target.term === optionTerm && target.campus === campus)?.contentVersion,
    ].filter((version): version is number => typeof version === 'number');
    return [campus, versions.length ? Math.max(...versions) : null];
  }));
  const optionTargets = useMemo(() => JSON.parse(optionTargetsKey) as [string, number | null][], [optionTargetsKey]);
  const loadFilterOptions = useCallback(async (
    field: FilterOptionsFieldV2,
    optionQuery?: string,
    signal?: AbortSignal,
  ) => {
    if (!optionTerm || optionTargets.length === 0) throw new Error('Filter options require a selected target.');
    const response = await runtime.product.filterOptions?.({
      contractVersion: 3,
      term: optionTerm,
      campuses: optionTargets.map(([campus]) => campus),
      field,
      ...(optionQuery === undefined || optionQuery.trim() === '' ? {} : { query: optionQuery }),
      ...(field === 'COURSE_NUMBER_BAND' ? {} : { limit: 50 }),
    }, signal);
    if (!response) throw new Error('Filter options are unavailable.');
    const published = response.targetVersions;
    const current = response.field === field && published.length === optionTargets.length
      && optionTargets.every(([campus, expected]) => published.some(({ target, contentVersion }) =>
        target.term === optionTerm && target.campus === campus && (expected === null || contentVersion === expected)));
    if (!current) throw new Error('Filter options do not match the selected Catalog publication.');
    return response;
  }, [optionTargets, optionTerm, runtime]);

  const applyScope = useCallback((scope: SearchScope) => {
    scopeApplyAbort.current?.abort();
    const abort = new AbortController();
    scopeApplyAbort.current = abort;
    const scoped = filtersForScope(filters, scope);
    const targetBoundSelectionCount = scoped.subjects.length
      + scoped.keywords.length
      + scoped.courseNumberBands.length
      + scoped.levels.length
      + scoped.core.codes.length
      + scoped.instructors.length
      + scoped.meetingLocations.locations.length
      + scoped.examCodes.length;
    if (targetBoundSelectionCount === 0) {
      invalidateScopeBoundWork();
      session.applyScope(scope, scoped);
      onFiltersChange?.(scoped);
      setScopeValidation(null);
      setQuery({ kind: 'IDLE' });
      setCourseDetail({ kind: 'CLOSED' });
      return;
    }
    setScopeValidation('PENDING');
    void revalidateScopeFilters(filters, scope, runtime, abort.signal)
      .then(({ filters: next, invalidValues }) => {
        if (abort.signal.aborted) return;
        if (invalidValues.length > 0) {
          setScopeValidation({ invalidValues, kind: 'INVALID' });
          return;
        }
        invalidateScopeBoundWork();
        session.applyScope(scope, next);
        onFiltersChange?.(next);
        setScopeValidation(null);
        setQuery({ kind: 'IDLE' });
        setCourseDetail({ kind: 'CLOSED' });
      })
      .catch(() => {
        if (!abort.signal.aborted) setScopeValidation('ERROR');
      });
  }, [
    filters,
    invalidateScopeBoundWork,
    onFiltersChange,
    runtime,
    session.applyScope,
  ]);

  const changeCandidateScope = useCallback((scope: SearchScope) => {
    scopeApplyAbort.current?.abort();
    setScopeValidation(null);
    session.setCandidateScope(scope);
  }, [session.setCandidateScope]);

  const labelForStableId = useCallback((stableId: FilterFieldId): string => {
    const definition = shellState.filterSchema.fields.find((field) => field.stableId === stableId);
    return definition !== undefined && isMessageKey(definition.i18nKey)
      ? i18n.t(definition.i18nKey)
      : i18n.t('filter.form_label');
  }, [i18n, shellState.filterSchema]);
  const describeInvalidValues = (invalidValues: readonly DynamicFilterInvalidValueV3[]): string =>
    invalidValues.map(({ field, value }) => `${labelForStableId(field)}: ${value}`).join(', ');
  const queryMessage = query.kind === 'VALIDATION_ERROR'
    ? i18n.t(filterSerializationIssueMessageKeys[query.issue])
    : query.kind === 'INVALID_OPTION'
      ? query.invalidValues.length === 0
        ? i18n.t('error.invalid_filter_option')
        : i18n.t('search.invalid_option_blocked', { values: describeInvalidValues(query.invalidValues) })
      : undefined;

  const conditionCount = activeConditionCount(filters);
  const summaryScope = appliedScope ?? candidateScope;
  const summaryTerm = summaryScope.term === null ? '–' : deterministicTermLabel(summaryScope.term, i18n);
  const summaryCampuses = summaryScope.campuses.length === 0 ? '–' : summaryScope.campuses.join(', ');
  const submitSummary = conditionCount === 0
    ? i18n.t('filter.submit_summary_none', { term: summaryTerm, campuses: summaryCampuses })
    : i18n.t('filter.submit_summary', {
      campuses: summaryCampuses,
      count: i18n.formatNumber(conditionCount),
      term: summaryTerm,
    });

  const retainedResponse = session.state.lastSuccessfulResponse;
  const draftChanged = session.state.lastSuccessfulRequest !== null
    && !sameFilterDefinition(effectiveFilters(filters), effectiveFilters(session.state.lastSuccessfulRequest.filters.values));
  const empty = retainedResponse !== null && retainedResponse.page.total === 0;
  // Diagnose only a genuinely empty page-1 result (page.total, not items.length:
  // an out-of-range page also has no items) while the scope is still searchable.
  const diagnosisRequest = query.kind === 'COURSES'
    && searchAvailable
    && retainedResponse !== null
    && retainedResponse.page.total === 0
    ? session.state.lastSuccessfulRequest
    : null;
  const diagnosis = useEmptyResultDiagnosis({ request: diagnosisRequest, runtime });
  const applyRelaxation = useCallback((relaxation: Relaxation) => {
    const next = relaxFilters(filters, relaxation);
    session.setDraftFilters(next, true);
    onFiltersChange?.(next);
    setCourseDetail({ kind: 'CLOSED' });
    void runSearch(1, false, next);
  }, [filters, onFiltersChange, runSearch, session.setDraftFilters]);
  const searchFailure = query.kind === 'ERROR' ? query.failure : undefined;
  const failedSearch = query.kind === 'ERROR' ? query.retry : null;
  const searchFeedback = (
    <SearchState
      scopeApplied={appliedScope !== null}
      failure={searchFailure}
      kind={query.kind}
      message={queryMessage}
      onRetry={failedSearch === null ? undefined : () => retryFailedSearch(failedSearch)}
    />
  );
  const retainedFeedback = query.kind === 'ERROR'
    || query.kind === 'NOT_READY'
    || query.kind === 'VALIDATION_ERROR'
    || query.kind === 'INVALID_OPTION'
    ? searchFeedback
    : null;

  let results;
  if (courseDetail.kind === 'LOADING') {
    results = <SearchState kind="LOADING" />;
  } else if (courseDetail.kind === 'ERROR') {
    results = (
      <SearchState
        failure={courseDetail.failure}
        kind="ERROR"
        onBack={closeCourseDetail}
        onRetry={() => { if (courseEntry) loadCourseDetail(courseEntry); }}
      />
    );
  } else if (courseDetail.kind === 'READY') {
    results = (
      <>
        <div className="bcsp-search-workspace__detail-actions">
          <ActionButton onClick={closeCourseDetail} tone="quiet">
            <span aria-hidden="true">←</span> {i18n.t('search.back_to_results')}
          </ActionButton>
          <p className="bcsp-search-workspace__route-meta">{i18n.t('search.course_detail_title')}</p>
        </div>
        <CourseDetailView
          expandedSectionDisclosures={session.state.expandedSectionDisclosures}
          onSectionDisclosureChange={session.setSectionDisclosureExpanded}
          onSectionNavigate={(key) => navigate(sectionHref(key))}
          response={courseDetail.response}
          sectionHref={sectionHref}
        />
      </>
    );
  } else if (retainedResponse === null) {
    results = searchFeedback;
  } else if (empty) {
    results = (
      <>
        {retainedFeedback}
        {draftChanged ? <ChangedFiltersNotice formId={filterFormId} changed disabled={!searchAvailable || query.kind === 'LOADING'} /> : null}
        <EmptySearchState />
        <EmptyResultDiagnosis
          disabled={query.kind !== 'COURSES'}
          labelFor={labelForStableId}
          onRelax={applyRelaxation}
          state={diagnosis}
        />
      </>
    );
  } else {
    results = (
      <>
        {retainedFeedback}
        <CourseResultsView
          filtersChanged={draftChanged}
          searchFormId={filterFormId}
          searchDisabled={!searchAvailable || query.kind === 'LOADING'}
          expandedSectionDisclosures={session.state.expandedSectionDisclosures}
          onCourseDetail={openCourseDetail}
          onEditFilters={() => {
            const rail = filtersRef.current;
            if (rail === null) return;
            rail.scrollTop = 0;
            rail.querySelector<HTMLElement>('#bcsp-search-filter-title')?.focus({ preventScroll: true });
            rail.scrollIntoView?.({ block: 'start', behavior: 'auto' });
          }}
          onPageChange={(page) => void runSearch(page, true)}
          onSectionDisclosureChange={session.setSectionDisclosureExpanded}
          onSectionNavigate={(key) => navigate(sectionHref(key))}
          response={retainedResponse}
          sectionHref={sectionHref}
        />
      </>
    );
  }
  return (
    <>
    {directSection === null ? null : <DirectSectionRoute runtime={runtime} sectionKey={directSection} />}
    {/*
      The Course workspace stays mounted under a Section route so the rail scroll,
      results page, and Section disclosures survive the round trip. `hidden` sits on
      this unclassed wrapper because .bcsp-search-workspace sets its own display.
    */}
    <div hidden={directSection !== null}>
    <div
      className="bcsp-search-workspace"
      data-search-mode="courses"
      data-has-results={retainedResponse !== null || undefined}
      ref={workspaceRef}
    >
      <SearchWorkspaceStyles />
      <section
        aria-labelledby="bcsp-search-filter-title"
        className="bcsp-search-workspace__filters"
        onPointerDown={(event) => {
          const target = event.target instanceof Element
            ? event.target.closest<HTMLButtonElement>('button:not(:disabled)')
            : null;
          if (target === null) return;
          target.dataset.pointerPressed = 'true';
        }}
        onPointerUp={(event) => {
          for (const target of event.currentTarget.querySelectorAll<HTMLElement>('[data-pointer-pressed="true"]')) {
            target.removeAttribute('data-pointer-pressed');
          }
        }}
        onPointerCancel={(event) => {
          for (const target of event.currentTarget.querySelectorAll<HTMLElement>('[data-pointer-pressed="true"]')) {
            target.removeAttribute('data-pointer-pressed');
          }
        }}
        onPointerLeave={(event) => {
          for (const target of event.currentTarget.querySelectorAll<HTMLElement>('[data-pointer-pressed="true"]')) {
            target.removeAttribute('data-pointer-pressed');
          }
        }}
        onKeyDown={(event) => {
          if (event.target !== event.currentTarget) return;
          const rail = event.currentTarget;
          if (rail.scrollHeight <= rail.clientHeight + 1) return;
          const pageStep = Math.max(44, Math.floor(rail.clientHeight * 0.9));
          if (event.key === 'Home') rail.scrollTop = 0;
          else if (event.key === 'End') rail.scrollTop = rail.scrollHeight;
          else if (event.key === 'PageDown') rail.scrollTop += pageStep;
          else if (event.key === 'PageUp') rail.scrollTop -= pageStep;
          else return;
          event.preventDefault();
        }}
        onScroll={(event) => session.saveFilterScrollTop(event.currentTarget.scrollTop)}
        ref={filtersRef}
        tabIndex={0}
      >
        {/*
          The page heading above already carries `search.course_intro`; repeating it
          verbatim inside the rail spent two lines saying nothing new (spec 6 step 1
          allows an intro, it does not require one), so the rail keeps only its title.
        */}
        <header className="bcsp-search-workspace__header">
          <h3 id="bcsp-search-filter-title" tabIndex={-1}>{i18n.t('search.filters_title')}</h3>
        </header>
        <div className="bcsp-search-workspace__scope">
          {externalScopeRejected ? (
            <p className="bcsp-search-workspace__scope-error" role="alert">
              {i18n.t('scope.external_definition_unavailable')}
            </p>
          ) : null}
          {typeof scopeValidation === 'object' && scopeValidation?.kind === 'INVALID' ? (
            <p className="bcsp-search-workspace__scope-error" role="alert">
              {i18n.t('scope.invalid_options_blocked', {
                values: describeInvalidValues(scopeValidation.invalidValues),
              })}
            </p>
          ) : null}
          {scopeValidation === 'ERROR' ? (
            <p className="bcsp-search-workspace__scope-error" role="alert">
              {i18n.t('scope.validation_failed')}
            </p>
          ) : null}
          <QueryScopeControl
            actionPending={scopeValidation === 'PENDING'}
            applied={appliedScope}
            candidate={candidateScope}
            discovery={shellState.discovery}
            onApply={applyScope}
            onCandidateChange={changeCandidateScope}
            renderUnavailableAction={renderUnavailableScopeAction}
            searchAvailable={searchAvailable}
            searchFormId={filterFormId}
            searchPending={query.kind === 'LOADING'}
            searchSlot={searchSlot}
            status={serviceStatus ?? null}
          />
        </div>
        <FilterPanel
          disabled={query.kind === 'LOADING' || !searchAvailable}
          discovery={shellState.discovery}
          formId={filterFormId}
          loadOptions={optionTerm && optionTargets.length ? loadFilterOptions : undefined}
          serviceStatus={serviceStatus}
          onChange={(next) => {
            detailAbort.current?.abort();
            detailAbort.current = null;
            detailScroll.current = null;
            previousCourseEntry.current = null;
            clearCourseEntry();
            session.setDraftFilters(next, true);
            onFiltersChange?.(next);
            setQuery({ kind: 'IDLE' });
            setCourseDetail({ kind: 'CLOSED' });
          }}
          onSubmit={() => void runSearch(1)}
          searchAvailable={searchAvailable}
          schema={shellState.filterSchema}
          validationIssue={query.kind === 'VALIDATION_ERROR'
            ? {
              issue: query.issue,
              message: i18n.t(filterSerializationIssueMessageKeys[query.issue]),
            }
            : undefined}
          value={filters}
        />
        <div className="bcsp-search-workspace__submit">
          <p className="bcsp-search-workspace__submit-summary">{submitSummary}</p>
          <div className="bcsp-search-workspace__submit-cell" ref={submitSlotRef} />
        </div>
      </section>
      <section
        aria-labelledby="bcsp-search-results-title"
        className="bcsp-search-workspace__results"
        ref={resultsRef}
      >
        <h3
          className="bcsp-visually-hidden"
          id="bcsp-search-results-title"
          ref={resultsHeadingRef}
          tabIndex={-1}
        >
          {i18n.t('search.results_title')}
        </h3>
        <div className="bcsp-search-workspace__state" data-query-state={query.kind.toLowerCase()}>
          {results}
        </div>
      </section>
    </div>
    </div>
    </>
  );
}

export function SearchWorkspace(props: SearchWorkspaceProps) {
  const existingSession = useOptionalSearchSession();
  if (existingSession !== null) return <SearchWorkspaceController {...props} />;
  return (
    <SearchSessionProvider>
      <SearchWorkspaceController {...props} />
    </SearchSessionProvider>
  );
}
