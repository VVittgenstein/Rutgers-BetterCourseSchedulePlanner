import type { IntentText } from './watch/intentLabels';
import { describeTermStatus, deterministicTermLabel } from './i18n/presenter';
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';

import { ShellStyles } from './application';
import {
  ActionButton,
  DesignSystemStyles,
  StatePanel,
} from './design-system';
import type { SupportedLocale } from './i18n/contract';
import { useBcspI18n, type BcspI18nRuntime } from './i18n/runtime';
import {
  PRODUCT_PROTOCOL_VERSION,
  isServiceStatusV2,
  useProductRuntimeState,
  type FilterStateV1,
  type ProductRuntimePort,
  type SectionKey,
  type ServiceOperationPhaseV1,
  type ServiceStatus,
  type WatchPolicyV1,
  searchDataProgress,
} from './product';
import {
  SearchSessionProvider,
  SearchWorkspace,
  useSearchSession,
  type QueryScopeUnavailableActionRenderer,
} from './search';
import { AppRouterProvider, RouterLink, useAppRouter } from './routing';
import {
  useServiceStatus,
  useShellDataState,
  type ServiceStatusResource,
  type ShellDataState,
} from './shell';
import {
  LiveWatchProvider,
  MAX_SELECTED_SECTIONS,
  useLiveWatch,
  WatchNotificationRegion,
  WatchReadinessRegion,
  WatchToastRegion,
  WatchWorkspace,
  WatchWorkspaceStyles,
  type WatchIntentPort,
} from './watch';

function retryBootstrap() {
  globalThis.location?.reload();
}

interface ServiceStatusPublisherValue {
  readonly publishCount: (count: number) => void;
  readonly publish: (resource: ServiceStatusResource | null) => void;
}

const ServiceStatusPublisherContext = createContext<ServiceStatusPublisherValue | null>(null);

function ServiceStatusPublisher({ resource }: { readonly resource: ServiceStatusResource }) {
  const publisher = useContext(ServiceStatusPublisherContext);
  useEffect(() => {
    publisher?.publish(resource);
    return () => publisher?.publish(null);
  }, [publisher, resource]);
  return null;
}

const BOOTSTRAP_SERVICE_RESOURCE: ServiceStatusResource = {
  connection: 'CONNECTING',
  retry: retryBootstrap,
  revision: 'bootstrap',
  snapshot: null,
};

const BOOTSTRAP_ERROR_RESOURCE: ServiceStatusResource = {
  ...BOOTSTRAP_SERVICE_RESOURCE,
  connection: 'INTERRUPTED',
};

export interface SharedWorkspaceExtension {
  readonly content: ReactNode;
  readonly intro: string;
  readonly navigationLabel: string;
  readonly path: string;
  readonly sequence: string;
  readonly title: string;
}

export interface SharedExperienceConfiguration {
  /**
   * Supplied by a target whose server keeps standing watch intent. Without
   * it the watch desk keeps its connection-scoped behaviour, where a watch
   * lives and dies with the socket that started it.
   */
  readonly watchIntentText?: IntentText | undefined;
  readonly watchIntent?: WatchIntentPort | undefined;
  readonly initialFilters?: FilterStateV1 | undefined;
  readonly initialSelectedSections?: readonly SectionKey[] | undefined;
  /** Target-specific desk capacity. Shared/public leaves this at nine. */
  readonly maximumSelectedSections?: number | undefined;
  readonly watchIntro?: string | undefined;
  readonly maximumAudible?: number | undefined;
  readonly initialVolume?: number | undefined;
  readonly initialWatchPolicy?: WatchPolicyV1 | undefined;
  readonly onFiltersChange?: ((filters: FilterStateV1) => void) | undefined;
  readonly onSelectedSectionsChange?: (
    (selected: readonly SectionKey[]) => void | Promise<void>
  ) | undefined;
  readonly onVolumeChange?: ((volume: number) => void) | undefined;
  readonly onWatchPolicyChange?: ((policy: WatchPolicyV1) => void) | undefined;
  readonly renderUnavailableScopeAction?: QueryScopeUnavailableActionRenderer | undefined;
}

export interface SharedApplicationProps {
  readonly experience?: SharedExperienceConfiguration | undefined;
  readonly onLocaleChange?: ((locale: SupportedLocale) => void) | undefined;
  readonly workspaceExtensions?: readonly SharedWorkspaceExtension[] | undefined;
}

function activeExtension(
  pathname: string,
  extensions: readonly SharedWorkspaceExtension[],
): SharedWorkspaceExtension | undefined {
  return extensions.find((extension) => extension.path === pathname);
}

function LanguageControl({
  i18n,
  onLocaleChange,
}: {
  readonly i18n: BcspI18nRuntime;
  readonly onLocaleChange?: ((locale: SupportedLocale) => void) | undefined;
}) {
  const changeLocale = (locale: SupportedLocale) => {
    void i18n.changeLocale(locale).then(() => onLocaleChange?.(locale));
  };
  return (
    <fieldset className="bcsp-language">
      <legend className="bcsp-visually-hidden">{i18n.t('app.locale_control')}</legend>
      <button
        aria-pressed={i18n.locale === 'en-US'}
        className="bcsp-language__button"
        onClick={() => changeLocale('en-US')}
        type="button"
      >
        EN / US
      </button>
      <button
        aria-pressed={i18n.locale === 'zh-CN'}
        className="bcsp-language__button"
        onClick={() => changeLocale('zh-CN')}
        type="button"
      >
        中文 / CN
      </button>
    </fieldset>
  );
}

function ShellFrame({
  children,
  i18n,
  maximumSelectedSections,
  watchIntro,
  onLocaleChange,
  workspaceExtensions,
}: {
  readonly children: ReactNode;
  readonly i18n: BcspI18nRuntime;
  readonly maximumSelectedSections: number;
  readonly watchIntro?: string | undefined;
  readonly onLocaleChange?: ((locale: SupportedLocale) => void) | undefined;
  readonly workspaceExtensions: readonly SharedWorkspaceExtension[];
}) {
  const { navigate, pathname } = useAppRouter();
  const navigationRef = useRef<HTMLElement | null>(null);
  const workspaceRef = useRef<HTMLElement | null>(null);
  const [statusResource, setStatusResource] = useState<ServiceStatusResource | null>(null);
  const publishStatus = useCallback((resource: ServiceStatusResource | null) => {
    setStatusResource(resource);
  }, []);
  const [selectedCount, publishCount] = useState(0);
  const statusPublisher = useMemo(() => ({ publish: publishStatus, publishCount }), [publishStatus]);
  const extension = activeExtension(pathname, workspaceExtensions);
  const sectionWorkspace = pathname.startsWith('/sections');
  const watchWorkspace = pathname === '/watch';
  const directSection = sectionWorkspace && pathname !== '/sections';
  const courseWorkspace = sectionWorkspace || (!watchWorkspace && extension === undefined);
  const workspaceTitle = extension?.title ?? (watchWorkspace
    ? i18n.t('app.nav_watch')
    : directSection
    ? i18n.t('search.section_detail_title')
    : i18n.t('search.course_workspace'));
  const workspaceIntro = extension?.intro ?? (watchWorkspace
    ? watchIntro ?? i18n.t('watch.desk_lede', { max: i18n.formatNumber(maximumSelectedSections) })
    : directSection
    ? i18n.t('search.section_detail_intro')
    : i18n.t('search.course_intro'));

  useEffect(() => {
    if (pathname === '/sections') navigate('/', { replace: true });
  }, [navigate, pathname]);

  useEffect(() => {
    if (window.matchMedia?.('(max-width: 47.999rem)').matches) {
      navigationRef.current?.querySelector<HTMLElement>('[aria-current="page"]')
        ?.scrollIntoView?.({ block: 'nearest', inline: 'nearest', behavior: 'auto' });
    }
  }, [pathname]);

  useEffect(() => {
    const navigation = navigationRef.current;
    const root = globalThis.document?.documentElement;
    if (navigation === null || root === undefined) return undefined;
    // The nav is sticky at the top of the viewport (overlaying the masthead) at wide widths
    // and a second sticky row under the masthead on phones, so its bottom edge is the
    // full height of the app bar in both layouts.
    const measure = () => {
      const bottom = Math.max(0, navigation.getBoundingClientRect().bottom);
      root.style.setProperty('--bcsp-navigation-height', `${bottom}px`);
    };
    measure();
    globalThis.addEventListener('resize', measure);
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(measure);
    observer?.observe(navigation);
    return () => {
      observer?.disconnect();
      globalThis.removeEventListener('resize', measure);
      root.style.removeProperty('--bcsp-navigation-height');
    };
  }, [workspaceExtensions.length]);

  return (
    <ServiceStatusPublisherContext.Provider value={statusPublisher}>
      <DesignSystemStyles />
      <ShellStyles />
      <a
        className="bcsp-skip-link"
        href="#bcsp-workspace"
        onClick={(event) => {
          // A plain activation (a primary click, or Enter on the link) moves focus to the
          // workspace without a #fragment navigation, so the address stays as it is and no
          // history entry without router state is added. Modified and non-primary clicks
          // keep the link's own behaviour. The href keeps this element a link (focusable, and
          // exposed with the link role) and gives those clicks and the context menu an
          // address to open or copy.
          const workspace = workspaceRef.current;
          if (
            workspace === null
            || event.defaultPrevented
            || event.button !== 0
            || event.metaKey
            || event.ctrlKey
            || event.shiftKey
            || event.altKey
          ) return;
          event.preventDefault();
          workspace.focus({ preventScroll: true });
          // Aligned like a #fragment target: .bcsp-main's scroll-margin-top clears the app bar.
          workspace.scrollIntoView?.({ behavior: 'auto', block: 'start' });
        }}
      >
        {i18n.t('app.skip_to_workspace')}
      </a>
      <header className="bcsp-masthead">
        <div className="bcsp-masthead__identity">
          <h1 className="bcsp-masthead__title">
            <span className="bcsp-masthead__mark">{i18n.t('app.brand_short')}</span>
            <span className="bcsp-masthead__name">{i18n.t('app.title')}</span>
          </h1>
        </div>
        <div className="bcsp-masthead__utility">
          <LanguageControl i18n={i18n} onLocaleChange={onLocaleChange} />
        </div>
      </header>
      <nav
        aria-label={i18n.t('app.navigation')}
        className="bcsp-navigation"
        data-extended={workspaceExtensions.length > 0 || undefined}
        ref={navigationRef}
      >
        <RouterLink
          aria-current={courseWorkspace ? 'page' : undefined}
          className="bcsp-navigation__link"
          data-active={courseWorkspace || undefined}
          to="/"
        >
          <span>01</span>{i18n.t('app.nav_courses')}
        </RouterLink>
        <RouterLink
          aria-current={watchWorkspace ? 'page' : undefined}
          className="bcsp-navigation__link"
          data-active={watchWorkspace || undefined}
          aria-label={i18n.t('app.nav_watch') + ', ' + i18n.t('watch.nav_selected', { count: selectedCount })}
          to="/watch"
        >
          <span>02</span>{i18n.t('app.nav_watch')}<data className="bcsp-navigation__count" value={selectedCount}>{i18n.formatNumber(selectedCount)}</data>
        </RouterLink>
        {workspaceExtensions.map((workspace, index) => (
          <RouterLink
            aria-current={extension?.path === workspace.path ? 'page' : undefined}
            className="bcsp-navigation__link"
            data-active={extension?.path === workspace.path || undefined}
            key={workspace.path}
            to={workspace.path}
          >
            <span>{String(index + 3).padStart(2, '0')}</span>{workspace.navigationLabel}
          </RouterLink>
        ))}
      </nav>
      <main className="bcsp-main" id="bcsp-workspace" ref={workspaceRef} tabIndex={-1}>
        <section className="bcsp-workspace" data-courses={pathname === '/' || undefined} aria-labelledby="bcsp-workspace-title">
          <header className="bcsp-workspace__heading">
            <div className="bcsp-workspace__identity">
              <h2 className="bcsp-workspace__title" id="bcsp-workspace-title">
                {workspaceTitle}
              </h2>
              <p className="bcsp-workspace__intro">{workspaceIntro}</p>
            </div>
            <div className="bcsp-workspace__status-slot">
              {statusResource === null ? null : <ServiceStatusBand resource={statusResource} />}
            </div>
          </header>
          {children}
        </section>
      </main>
      <footer className="bcsp-footer">
        <span className="bcsp-footer__copyright">
          Copyright (c) 2026 VVittgenstein
        </span>
      </footer>
    </ServiceStatusPublisherContext.Provider>
  );
}

function InitialState({
  detail,
  heading,
  kind,
  retry,
}: {
  readonly detail: string;
  readonly heading: string;
  readonly kind: 'loading' | 'empty' | 'error';
  readonly retry?: (() => void) | undefined;
}) {
  const { t } = useBcspI18n();
  return (
    <div className="bcsp-state-wrap">
      <StatePanel
        action={retry === undefined ? undefined : (
          <ActionButton onClick={retry} tone="accent">{t('action.retry')}</ActionButton>
        )}
        detail={detail}
        heading={heading}
        kind={kind}
      />
    </div>
  );
}

const SERVICE_PHASE_KEYS = {
  STARTING: 'service.phase.starting',
  DISCOVERING: 'service.phase.discovering',
  CATALOG_FETCH: 'service.phase.catalog_fetch',
  CATALOG_PROCESS: 'service.phase.catalog_process',
  CATALOG_PUBLISH: 'service.phase.catalog_publish',
  OPEN_FETCH: 'service.phase.open_fetch',
  IDLE: 'service.phase.idle',
  RETRY_WAIT: 'service.phase.retry_wait',
  STOPPED: 'service.phase.stopped',
} as const satisfies Record<ServiceOperationPhaseV1, Parameters<BcspI18nRuntime['t']>[0]>;

const SERVICE_STAGE_KEYS = {
  CATALOG_FETCH: 'service.phase.catalog_fetch',
  CATALOG_PROCESS: 'service.phase.catalog_process',
  OPEN_FETCH: 'service.phase.open_fetch',
  SNAPSHOT_PUBLISH: 'service.phase.catalog_publish',
} as const;

function targetLabel(status: ServiceStatus): string | null {
  if (isServiceStatusV2(status)) {
    const target = status.operations[0]?.target;
    return target === undefined ? null : `${target.term} / ${target.campus}`;
  }
  const target = status.operation.target;
  return target === null ? null : `${target.term} / ${target.campus}`;
}

function ServiceStatusBand({ resource }: { readonly resource: ServiceStatusResource }) {
  const i18n = useBcspI18n();
  const cardRef = useRef<HTMLElement | null>(null);
  const status = resource.snapshot;
  const interrupted = resource.connection === 'INTERRUPTED';
  // A failed start has no status connection to retry: the page panel below offers
  // the same reload, so the card does not repeat it.
  const offersRetry = interrupted && resource !== BOOTSTRAP_ERROR_RESOURCE;
  const progress = searchDataProgress(status);
  const retrying = status !== null && (isServiceStatusV2(status)
    ? status.targets.some((target) => target.nextRetryAt !== null) || status.issues.some((issue) => issue.retryAt !== null)
    : status.operation.phase === 'RETRY_WAIT');
  const terms = status && isServiceStatusV2(status) ? status.automaticTermSummaries
    .map(({ term }) => ({ term, ...describeTermStatus(status, term, i18n) })) : [];
  const hasTargets = terms.some((term) => term.total > 0);
  const affected = terms.filter((term) => (!hasTargets || term.total > 0) && term.readiness !== 'ready'
    || term.active || term.terminal || term.retrying);
  const termDescriptions = affected.map((term) => [
    deterministicTermLabel(term.term, i18n), term.label + ' ' + term.ready + '/' + term.total, term.activity,
  ].filter(Boolean).join(' · '));
  const serviceLevel = status?.level ?? 'INITIALIZING';
  const announcements = {
    INITIALIZING: 'service.announce.initializing', PARTIALLY_READY: 'service.announce.partially_ready',
    READY: 'service.announce.ready', DEGRADED: 'service.announce.degraded', ERROR: 'service.announce.error',
  } as const;
  const announcedLevel = i18n.t(announcements[serviceLevel]);
  const announce = interrupted ? i18n.t('service.connection_interrupted') + '. ' + announcedLevel : announcedLevel;
  const failed = interrupted || serviceLevel === 'ERROR' || serviceLevel === 'DEGRADED';
  const level = interrupted ? i18n.t('service.connection_interrupted')
    : termDescriptions.length ? [...(failed ? [announcedLevel] : []), ...termDescriptions].join(' / ')
    : failed ? announcedLevel
    : progress.ready ? i18n.t('service.overall_ready')
    : retrying ? i18n.t('service.overall_retrying')
    : progress.anyReady ? i18n.t('service.overall_partial', { count: progress.current })
    : i18n.t('service.overall_preparing');
  const phase = status === null
    ? i18n.t('service.phase.starting')
    : isServiceStatusV2(status)
      ? status.operations[0] === undefined
        ? i18n.t('service.phase.idle')
        : i18n.t(SERVICE_STAGE_KEYS[status.operations[0].stage])
      : i18n.t(SERVICE_PHASE_KEYS[status.operation.phase]);
  const target = status === null ? null : targetLabel(status);
  const summaries = status !== null && isServiceStatusV2(status)
    ? status.automaticTermSummaries
    : null;
  return (
    <section
      aria-label={i18n.t('app.system_status')}
      className="bcsp-service-status"
      data-connection={resource.connection.toLowerCase()}
      data-expanded={interrupted || retrying || status?.level === 'ERROR' || status?.level === 'DEGRADED' || undefined}
      data-level={status?.level.toLowerCase() ?? 'initializing'}
      id="bcsp-system-status"
      ref={cardRef}
      tabIndex={-1}
    >
      <div className="bcsp-service-status__lead">
        <span
          className="bcsp-service-status__signal"
          data-loading={(!terms.length || terms.some((term) => term.active)) && !progress.ready && !failed || undefined}
          aria-hidden="true"
        />
        <div>
          <p className="bcsp-service-status__kicker">{i18n.t('service.status_label')}</p>
          <p className="bcsp-service-status__headline" id="bcsp-system-status-headline">{level}</p>
        </div>
        {/* Recovery stays in the first row, outside the collapsed diagnostics. The
            headline describes it, so it is told apart from a page panel's Retry. */}
        {offersRetry ? (
          <button
            aria-describedby="bcsp-system-status-headline"
            className="bcsp-action bcsp-action--accent bcsp-service-status__retry"
            onClick={(event) => {
              // Retrying ends the interruption and removes this button: keep keyboard
              // focus in the card instead of letting it fall to <body>.
              if (globalThis.document?.activeElement === event.currentTarget) {
                cardRef.current?.focus({ preventScroll: true });
              }
              resource.retry();
            }}
            type="button"
          >
            {i18n.t('action.retry')}
          </button>
        ) : null}
      </div>
      <div className="bcsp-service-status__operation">
        <span className="bcsp-service-status__label">{i18n.t('service.current_operation')}</span>
        <strong>{phase}</strong>
      </div>
      <div className="bcsp-service-status__progress">
        <progress
          aria-label={i18n.t('service.overall_progress')}
          aria-valuetext={i18n.t('service.progress_percent', { percent: progress.percent })}
          max={Math.max(1, progress.total)}
          value={progress.current}
        />
        <span aria-hidden="true">{i18n.formatNumber(progress.percent)}%</span>
      </div>
      <dl className="bcsp-service-status__counts">
        {summaries === null ? (
          <>
            <div>
              <dt>{i18n.t('service.catalog')}</dt>
              <dd>{`${progress.catalog.current}/${progress.catalog.total}`}</dd>
            </div>
            <div>
              <dt>{i18n.t('service.open')}</dt>
              <dd>{`${progress.open.current}/${progress.open.total}`}</dd>
            </div>
          </>
        ) : summaries.map((summary) => (
          <div key={summary.term}>
            <dt><samp>{summary.term}</samp></dt>
            <dd>{`${summary.readyTargetCount}/${summary.totalTargetCount}`}</dd>
          </div>
        ))}
      </dl>
      <details className="bcsp-service-status__detail">
        <summary>{i18n.t('service.diagnostics')}</summary>
        <div className="bcsp-service-status__diagnostics">
          <p>{interrupted ? i18n.t('service.connection_interrupted') : i18n.t('service.activity_detail')}</p>
          {target === null ? null : <samp>{target}</samp>}
          {status !== null && isServiceStatusV2(status) ? status.operations.map((operation, index) => (
            <samp key={`${operation.target.term}:${operation.target.campus}:${operation.stage}:${operation.startedAt}:${index}`}>
              {operation.target.term} / {operation.target.campus} / {operation.stage}
            </samp>
          )) : null}
          {status !== null && isServiceStatusV2(status) ? status.targets
            .filter(({ error }) => error !== null)
            .map(({ error, stage, target: errorTarget }) => (
              <samp key={`${errorTarget.term}:${errorTarget.campus}:${error?.traceId ?? ''}`}>
                {errorTarget.term} / {errorTarget.campus} / {stage ?? 'IDLE'} / {error?.code}
              </samp>
            )) : null}
          {status?.issues.map((issue) => (
            <samp key={`${issue.component}:${issue.code}:${issue.target?.term ?? ''}:${issue.target?.campus ?? ''}`}>
              {issue.component} / {issue.code}
            </samp>
          ))}
        </div>
      </details>
      <p className="bcsp-visually-hidden" aria-atomic="true" aria-live="polite" role="status">
        {announce}
      </p>
    </section>
  );
}

function ReadyCatalogContent({
  experience,
  runtime,
  serviceStatus,
  state,
}: {
  readonly experience: SharedExperienceConfiguration;
  readonly runtime: ProductRuntimePort;
  readonly serviceStatus: ServiceStatus | null;
  readonly state: Extract<ShellDataState, { status: 'READY' }>;
}) {
  const { pathname } = useAppRouter();

  return (
    <>
      <div hidden={pathname === '/watch'}>
          <SearchWorkspace
            initialFilters={experience.initialFilters}
            onFiltersChange={experience.onFiltersChange}
            renderUnavailableScopeAction={experience.renderUnavailableScopeAction}
            runtime={runtime}
            serviceStatus={serviceStatus}
            shellState={state}
          />
      </div>
      <div hidden={pathname !== '/watch'}>
        <WatchWorkspace
          maximumAudible={experience.maximumAudible}
          initialPolicy={experience.initialWatchPolicy}
          onPolicyChange={experience.onWatchPolicyChange}
        />
      </div>
    </>
  );
}

function ReadyCatalog({
  experience,
  runtime,
  serviceStatus,
  state,
}: {
  readonly runtime: ProductRuntimePort;
  readonly serviceStatus: ServiceStatus | null;
  readonly experience: SharedExperienceConfiguration;
  readonly state: Extract<ShellDataState, { status: 'READY' }>;
}) {
  return (
    <ReadyCatalogContent
      experience={experience}
      runtime={runtime}
      serviceStatus={serviceStatus}
      state={state}
    />
  );
}

function ReadyRuntime({
  experience,
  runtime,
}: {
  readonly experience: SharedExperienceConfiguration;
  readonly runtime: ProductRuntimePort;
}) {
  const { t } = useBcspI18n();
  const searchSession = useSearchSession();
  const { selected, updateWatchableTerms } = useLiveWatch();
  const publisher = useContext(ServiceStatusPublisherContext);
  useEffect(() => { publisher?.publishCount(selected.length); }, [publisher, selected.length]);
  const service = useServiceStatus(
    runtime,
    undefined,
    searchSession.state.appliedScope ?? undefined,
  );
  const watchableTermKey = service.snapshot !== null && isServiceStatusV2(service.snapshot)
    ? `${service.snapshot.termWindow.currentTerm}\u0000${service.snapshot.termWindow.nextTerm}`
    : '';
  useEffect(() => {
    if (service.snapshot !== null && isServiceStatusV2(service.snapshot)) {
      updateWatchableTerms([
        service.snapshot.termWindow.currentTerm,
        service.snapshot.termWindow.nextTerm,
      ]);
    } else {
      updateWatchableTerms([]);
    }
  }, [service.snapshot, updateWatchableTerms, watchableTermKey]);
  const { retry, state } = useShellDataState(runtime, service.revision, service.snapshot);
  if (state.status === 'LOADING') {
    return <><ServiceStatusPublisher resource={service} /><InitialState detail={t('app.loading_body')} heading={t('app.loading_title')} kind="loading" /></>;
  }
  if (state.status === 'ERROR') {
    return (
      <><ServiceStatusPublisher resource={service} /><InitialState
          detail={t('app.catalog_error_body')}
          heading={t('app.catalog_error_title')}
          kind="error"
          retry={retry}
        /></>
    );
  }
  if (state.status === 'EMPTY') {
    return (
      <><ServiceStatusPublisher resource={service} /><InitialState
          detail={t('app.no_targets_body')}
          heading={t('app.no_targets_title')}
          kind="empty"
          retry={retry}
        /></>
    );
  }
  return <><ServiceStatusPublisher resource={service} /><ReadyCatalog
      experience={experience}
      runtime={runtime}
      serviceStatus={service.snapshot}
      state={state}
    /></>;
}

function ReadyProduct({
  experience,
  runtime,
  workspaceExtensions,
}: {
  readonly experience: SharedExperienceConfiguration;
  readonly runtime: ProductRuntimePort;
  readonly workspaceExtensions: readonly SharedWorkspaceExtension[];
}) {
  const { pathname } = useAppRouter();
  const extension = activeExtension(pathname, workspaceExtensions);
  return (
    <SearchSessionProvider>
      <LiveWatchProvider
        initialSelected={experience.initialSelectedSections}
        initialWatchableTerms={[]}
        initialVolume={experience.initialVolume}
        intent={experience.watchIntent}
        intentText={experience.watchIntentText}
        maximumSelectedSections={experience.maximumSelectedSections}
        onSelectedChange={experience.onSelectedSectionsChange}
        onVolumeChange={experience.onVolumeChange}
        runtime={runtime}
      >
        <WatchWorkspaceStyles />
        <WatchReadinessRegion />
        <WatchNotificationRegion />
        <div hidden={extension !== undefined}>
          <ReadyRuntime experience={experience} runtime={runtime} />
        </div>
        {extension?.content ?? null}
        <WatchToastRegion />
      </LiveWatchProvider>
    </SearchSessionProvider>
  );
}

export function SharedApplication({
  experience = {},
  onLocaleChange,
  workspaceExtensions = [],
}: SharedApplicationProps = {}) {
  const i18n = useBcspI18n();
  const productRuntime = useProductRuntimeState();
  return (
    <AppRouterProvider>
      <div
        className="bcsp-shell"
        data-bcsp-locale={i18n.locale}
        data-bcsp-product-error={
          productRuntime.status === 'ERROR' ? productRuntime.reason : undefined
        }
        data-bcsp-product-protocol={PRODUCT_PROTOCOL_VERSION}
        data-bcsp-product-state={productRuntime.status}
        data-bcsp-shared-application=""
      >
        <ShellFrame
          i18n={i18n}
          maximumSelectedSections={experience.maximumSelectedSections ?? MAX_SELECTED_SECTIONS}
          watchIntro={experience.watchIntro}
          onLocaleChange={onLocaleChange}
          workspaceExtensions={workspaceExtensions}
        >
          {productRuntime.status === 'LOADING' ? (
            <>
              <ServiceStatusPublisher resource={BOOTSTRAP_SERVICE_RESOURCE} />
              <InitialState
                detail={i18n.t('app.loading_body')}
                heading={i18n.t('app.loading_title')}
                kind="loading"
              />
            </>
          ) : productRuntime.status === 'ERROR' ? (
            <>
              <ServiceStatusPublisher resource={BOOTSTRAP_ERROR_RESOURCE} />
              <InitialState
                detail={i18n.t('app.bootstrap_error_body')}
                heading={i18n.t('app.bootstrap_error_title')}
                kind="error"
                retry={retryBootstrap}
              />
            </>
          ) : (
            <ReadyProduct
              experience={experience}
              runtime={productRuntime.runtime}
              workspaceExtensions={workspaceExtensions}
            />
          )}
        </ShellFrame>
      </div>
    </AppRouterProvider>
  );
}
