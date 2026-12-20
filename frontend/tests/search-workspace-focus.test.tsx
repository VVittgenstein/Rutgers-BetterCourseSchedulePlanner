// @vitest-environment jsdom

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { useState } from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { SharedApplication } from '../src/ui/shared/SharedApplication';
import { BcspI18nProvider } from '../src/ui/shared/i18n/runtime';
import type {
  CatalogDiscoveryResponseV1,
  CourseDetailResponseV1,
  CourseQueryResponseV1,
  FilterSchemaV1,
  ProductApiPort,
  ProductRuntimePort,
  ServiceStatusV2,
  SectionDetailResponseV1,
} from '../src/ui/shared/product';
import { ProductClientError, ProductRuntimeProvider } from '../src/ui/shared/product';
import { AppRouterProvider, RouterLink, useAppRouter } from '../src/ui/shared/routing';
import type {
  CourseDetailViewProps,
  CourseResultsViewProps,
  SectionDetailViewProps,
} from '../src/ui/shared/search/results';
import { SearchSessionProvider, SearchWorkspace } from '../src/ui/shared/search';
import type { ShellDataState } from '../src/ui/shared/shell';

vi.mock('../src/ui/shared/search/results', () => ({
  CourseDetailView: ({ onSectionNavigate }: CourseDetailViewProps) => <>
    <h2>Resolved course detail</h2>
    <button type="button" onClick={() => onSectionNavigate?.({ term: TERM, campus: 'NB', index: '12345' })}>Inspect Section</button>
  </>,
  CourseResultsView: ({
    expandedSectionDisclosures,
    onCourseDetail,
    onPageChange,
    onSectionDisclosureChange,
    onSectionNavigate,
    response,
  }: CourseResultsViewProps) => (
    <div data-course-group="01:198:211">
      <p>Course results page {response.page.page}</p>
      <button
        className="search-results__button"
        data-course-key={JSON.stringify(['72026', 'NB', '01:198:211'])}
        onClick={() => onCourseDetail({ campus: 'NB', courseString: '01:198:211', term: '72026' })}
        type="button"
      >
        Open course detail
      </button>
      {response.items.some(({ group }) => group.key.campus === 'NK') && <button
        className="search-results__button" data-course-key={JSON.stringify([TERM, 'NK', '01:198:211'])}
        onClick={() => onCourseDetail({ campus: 'NK', courseString: '01:198:211', term: TERM })}>Newark course detail</button>}
      <button onClick={() => onPageChange(2)} type="button">Next result page</button>
      <button
        aria-expanded={expandedSectionDisclosures?.has('mock-variant') ?? false}
        onClick={() => onSectionDisclosureChange?.(
          'mock-variant',
          !(expandedSectionDisclosures?.has('mock-variant') ?? false),
        )}
        type="button"
      >
        Toggle Section disclosure
      </button>
      <button
        onClick={() => onSectionNavigate?.({ campus: 'NB', index: '12345', term: '72026' })}
        type="button"
      >
        Open Section detail
      </button>
    </div>
  ),
  SectionDetailView: (_props: SectionDetailViewProps) => <h2>Resolved section detail</h2>,
}));

const SCHEMA = JSON.parse(readFileSync(
  resolve(process.cwd(), '../crates/bcsp-contracts/tests/golden/filter-schema-v1.json'),
  'utf8',
)) as FilterSchemaV1;
const TERM = '72026';
const NEXT_TERM = '92026';

const known = (value: string) => ({
  knowledge: 'KNOWN',
  presence: { presence: 'PRESENT', value },
} as const);

const point = {
  contentVersion: 1,
  observationId: '20000000-0000-4000-8000-000000000001',
  observedAt: '2026-07-15T00:00:00Z',
} as const;

const discovery: CatalogDiscoveryResponseV1 = {
  contractVersion: 1,
  observedAt: point.observedAt,
  sources: [],
  status: {
    availability: 'CURRENT',
    error: null,
    isStale: false,
    lastSuccess: point,
    latestAttempt: point,
  },
  coreCodeDictionaries: [],
  subjects: [],
  targets: [{
    campusLabel: known('New Brunswick'),
    key: { campus: 'NB', term: TERM },
    provenance: {
      ...point,
      payloadDigest: 'a'.repeat(64),
      sourceId: 'synthetic-selector',
      sourceKind: 'SELECTOR',
    },
    termLabel: known('Upstream label must not render'),
  }],
};

const shellState: Extract<ShellDataState, { status: 'READY' }> = {
  discovery,
  discoveryState: 'CURRENT',
  filterCount: 18,
  filterSchema: SCHEMA,
  status: 'READY',
};

function response(page: number): CourseQueryResponseV1 {
  return {
    contractVersion: 3,
    items: [{ group: { key: { term: TERM, campus: 'NB', courseString: '01:198:211' }, variantKeys: [] }, explanation: { outcome: 'MATCH', reasons: [] }, variants: [] }],
    page: { page, pageSize: 25, total: 50, totalPages: 2 },
  };
}

function runtimeWith(product: Partial<ProductApiPort>): ProductRuntimePort {
  return {
    dispose() {},
    product: product as ProductApiPort,
    watch: {} as ProductRuntimePort['watch'],
  };
}

const readyStatus = {
  contractVersion: 2,
  observedAt: point.observedAt,
  runtime: 'LOCAL',
  level: 'PARTIALLY_READY',
  discovery: discovery.status,
  termWindow: {
    currentTerm: TERM,
    nextTerm: NEXT_TERM,
    visibleTerms: [
      { term: '02026', relativeOffset: -2, publication: 'PUBLISHED', autoManaged: false, manualPullAllowed: true, watchable: false },
      { term: '12026', relativeOffset: -1, publication: 'PUBLISHED', autoManaged: false, manualPullAllowed: true, watchable: false },
      { term: TERM, relativeOffset: 0, publication: 'PUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
      { term: NEXT_TERM, relativeOffset: 1, publication: 'UNPUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
      { term: '02027', relativeOffset: 2, publication: 'UNPUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
    ],
  },
  automaticTermSummaries: [
    { term: TERM, readyTargetCount: 1, totalTargetCount: 3 },
    { term: NEXT_TERM, readyTargetCount: 0, totalTargetCount: 0 },
    { term: '02027', readyTargetCount: 0, totalTargetCount: 0 },
  ],
  operations: [],
  targets: [{
    target: { campus: 'NB', term: TERM }, primary: true,
    snapshotAvailability: 'READY', workState: 'IDLE', stage: null, usable: true,
    catalogContentVersion: 1, lastCompleteAt: point.observedAt, nextRetryAt: null, error: null,
  }],
  issues: [],
} satisfies ServiceStatusV2;

function applyScope(): void {
  fireEvent.click(screen.getByRole('checkbox', { name: /NB/u }));
  fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('search focus continuity', () => {
  it.each(['Home', 'End', 'PageUp', 'PageDown'] as const)(
    'leaves %s to the document when the filter rail is not independently scrollable',
    (key) => {
      const runtime = runtimeWith({});
      render(
        <BcspI18nProvider initialLocale="en-US">
          <AppRouterProvider initialPath="/">
            <SearchSessionProvider>
              <SearchWorkspace runtime={runtime} serviceStatus={readyStatus} shellState={shellState} />
            </SearchSessionProvider>
          </AppRouterProvider>
        </BcspI18nProvider>,
      );

      const filterRail = document.querySelector<HTMLElement>('.bcsp-search-workspace__filters');
      expect(filterRail).not.toBeNull();
      if (filterRail === null) throw new Error('Expected the filter rail.');
      Object.defineProperty(filterRail, 'clientHeight', { configurable: true, value: 900 });
      Object.defineProperty(filterRail, 'scrollHeight', { configurable: true, value: 900 });

      const event = new KeyboardEvent('keydown', { bubbles: true, cancelable: true, key });
      filterRail.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(false);
    },
  );

  it.each([
    { key: 'Home', start: 450, expected: 0 },
    { key: 'End', start: 450, expected: 1200 },
    { key: 'PageUp', start: 450, expected: 180 },
    { key: 'PageDown', start: 450, expected: 720 },
  ] as const)(
    'handles $key inside the independently scrollable desktop filter rail',
    ({ expected, key, start }) => {
      const runtime = runtimeWith({});
      render(
        <BcspI18nProvider initialLocale="en-US">
          <AppRouterProvider initialPath="/">
            <SearchSessionProvider>
              <SearchWorkspace runtime={runtime} serviceStatus={readyStatus} shellState={shellState} />
            </SearchSessionProvider>
          </AppRouterProvider>
        </BcspI18nProvider>,
      );

      const filterRail = document.querySelector<HTMLElement>('.bcsp-search-workspace__filters');
      expect(filterRail).not.toBeNull();
      if (filterRail === null) throw new Error('Expected the filter rail.');
      Object.defineProperty(filterRail, 'clientHeight', { configurable: true, value: 300 });
      Object.defineProperty(filterRail, 'scrollHeight', { configurable: true, value: 1200 });
      filterRail.scrollTop = start;

      const event = new KeyboardEvent('keydown', { bubbles: true, cancelable: true, key });
      filterRail.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(true);
      expect(filterRail.scrollTop).toBe(expected);
    },
  );

  it('applies press displacement only to pointer input, never keyboard activation', () => {
    const runtime = runtimeWith({});
    render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchSessionProvider>
            <SearchWorkspace runtime={runtime} serviceStatus={readyStatus} shellState={shellState} />
          </SearchSessionProvider>
        </AppRouterProvider>
      </BcspI18nProvider>,
    );

    applyScope();
    const filterRail = document.querySelector<HTMLElement>('.bcsp-search-workspace__filters');
    const search = screen.getByRole('button', { name: 'Search' });
    expect(filterRail).not.toBeNull();
    if (filterRail === null) throw new Error('Expected the filter rail.');

    search.focus();
    for (const key of [' ', 'Enter']) {
      fireEvent.keyDown(search, { key });
      expect(search.hasAttribute('data-pointer-pressed')).toBe(false);
      fireEvent.keyUp(search, { key });
    }

    fireEvent.pointerDown(search, { pointerId: 7, pointerType: 'mouse' });
    expect(search.getAttribute('data-pointer-pressed')).toBe('true');
    fireEvent.pointerCancel(search, { pointerId: 7, pointerType: 'mouse' });
    expect(search.hasAttribute('data-pointer-pressed')).toBe(false);

    fireEvent.pointerDown(search, { pointerId: 8, pointerType: 'mouse' });
    expect(search.getAttribute('data-pointer-pressed')).toBe('true');
    fireEvent.pointerLeave(filterRail, { pointerId: 8, pointerType: 'mouse' });
    expect(search.hasAttribute('data-pointer-pressed')).toBe(false);

    fireEvent.pointerDown(search, { pointerId: 9, pointerType: 'mouse' });
    expect(search.getAttribute('data-pointer-pressed')).toBe('true');
    fireEvent.pointerUp(search, { pointerId: 9, pointerType: 'mouse' });
    expect(search.hasAttribute('data-pointer-pressed')).toBe(false);
  });

  it('restores the independently scrolling filter rail after the Course workspace remounts', async () => {
    const scrollTo = vi.spyOn(globalThis, 'scrollTo').mockImplementation(() => undefined);
    const runtime = runtimeWith({});

    function RemountHarness() {
      const [mounted, setMounted] = useState(true);
      return (
        <>
          <button onClick={() => setMounted((current) => !current)} type="button">
            {mounted ? 'Leave Courses' : 'Return to Courses'}
          </button>
          {mounted ? (
            <SearchWorkspace runtime={runtime} serviceStatus={readyStatus} shellState={shellState} />
          ) : <p>Another workspace</p>}
        </>
      );
    }

    render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchSessionProvider>
            <RemountHarness />
          </SearchSessionProvider>
        </AppRouterProvider>
      </BcspI18nProvider>,
    );

    const firstFilterRail = document.querySelector<HTMLElement>('.bcsp-search-workspace__filters');
    expect(firstFilterRail).not.toBeNull();
    if (firstFilterRail === null) throw new Error('Expected the filter rail.');
    firstFilterRail.scrollTop = 731;
    fireEvent.scroll(firstFilterRail);

    fireEvent.click(screen.getByRole('button', { name: 'Leave Courses' }));
    expect(screen.getByText('Another workspace')).toBeTruthy();
    scrollTo.mockClear();
    fireEvent.click(screen.getByRole('button', { name: 'Return to Courses' }));

    const restoredFilterRail = document.querySelector<HTMLElement>('.bcsp-search-workspace__filters');
    expect(restoredFilterRail).not.toBe(firstFilterRail);
    await waitFor(() => expect(restoredFilterRail?.scrollTop).toBe(731));
    expect(scrollTo).not.toHaveBeenCalled();
  });

  it('refreshes the six applied dictionaries only when their catalog publication changes', async () => {
    const fields = ['COURSE_LEVEL', 'COURSE_NUMBER_BAND', 'EXAM_CODE', 'INSTRUCTOR', 'KEYWORD', 'MEETING_LOCATION'];
    let version = 1;
    const target = { term: TERM, campus: 'NB' };
    const requests: string[] = [];
    const filterOptions: ProductApiPort['filterOptions'] = async (request) => {
      requests.push(request.field);
      const value = request.field === 'COURSE_NUMBER_BAND' ? String(version * 100) : request.field + version;
      return { contractVersion: 3, field: request.field, options: [{ value, label: request.field + ' V' + version }],
        targetVersions: [{ target, contentVersion: version }], truncated: false };
    };
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>(async (request) => response(request.page.page));
    const runtime = runtimeWith({ searchCourses, filterOptions });
    const frame = () => (
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchWorkspace runtime={runtime}
            serviceStatus={{ ...readyStatus, targets: readyStatus.targets.map((entry) => ({ ...entry, catalogContentVersion: version })) }}
            shellState={{ ...shellState, discovery: { ...discovery, coreCodeDictionaries: [{
              target, contentVersion: version, options: [], provenance: {
                target, source: 'RUTGERS_CATALOG', observationId: point.observationId,
                observedAt: point.observedAt, payloadDigest: 'a'.repeat(64),
              },
            }] } }} />
        </AppRouterProvider>
      </BcspI18nProvider>
    );
    const view = render(frame());
    const expectOptions = (published: number, displayed: boolean) => {
      for (const field of fields) {
        const option = field === 'COURSE_NUMBER_BAND'
          ? view.container.querySelector('input[type="checkbox"][value="' + published * 100 + '"]')
          : screen.queryByText(field + ' V' + published, { exact: true });
        expect(option !== null, field).toBe(displayed);
      }
    };
    applyScope();
    await waitFor(() => expectOptions(1, true));
    await waitFor(() => expect([...requests].sort()).toEqual(fields));
    requests.length = 0;
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');
    fireEvent.click(screen.getByRole('button', { name: 'Next result page' }));
    await screen.findByText('Course results page 2');
    view.rerender(frame());
    // Searchable pickers debounce by 180 ms; also observe their full request window.
    await act(async () => { await new Promise((done) => setTimeout(done, 220)); });
    expect(requests).toEqual([]);
    version = 2;
    view.rerender(frame());
    await waitFor(() => expectOptions(2, true));
    expectOptions(1, false);
    await waitFor(() => expect([...requests].sort()).toEqual(fields));
  });

  it('recovers only unpublished dictionaries after the status advances before prepared serving', async () => {
    const fields = ['COURSE_LEVEL', 'COURSE_NUMBER_BAND', 'EXAM_CODE', 'INSTRUCTOR', 'KEYWORD', 'MEETING_LOCATION'];
    const target = { term: TERM, campus: 'NB' };
    let phase: 'initial' | 'blocked' | 'mixed' | 'ready' = 'initial';
    let finishDelayed!: () => void;
    const delayed = new Promise<void>((done) => { finishDelayed = done; });
    const calls: string[] = [];
    const filterOptions: ProductApiPort['filterOptions'] = async ({ field }) => {
      calls.push(field);
      if (phase === 'blocked') throw new ProductClientError(503, null);
      if (phase === 'mixed' && field === 'EXAM_CODE') {
        await delayed;
        throw new ProductClientError(503, null);
      }
      const version = phase === 'initial' || (phase === 'mixed' && field === 'INSTRUCTOR') ? 1 : 2;
      const campus = phase === 'mixed' && field === 'MEETING_LOCATION' ? 'NK' : 'NB';
      return { contractVersion: 3, field, options: [{ value: field, label: field + ' publication ' + version }],
        targetVersions: [{ target: { term: TERM, campus }, contentVersion: version }], truncated: false };
    };
    const runtime = runtimeWith({ filterOptions });
    const statusFor = (version: number, poll: number): ServiceStatusV2 => ({
      ...readyStatus, observedAt: '2026-07-15T00:00:0' + poll + 'Z',
      targets: readyStatus.targets.map((row) => ({ ...row, catalogContentVersion: version })),
    });
    const discoveryFor = (version: number): CatalogDiscoveryResponseV1 => ({
      ...discovery, coreCodeDictionaries: [{ target, contentVersion: version, options: [],
        provenance: { target, source: 'RUTGERS_CATALOG', observationId: point.observationId, observedAt: point.observedAt, payloadDigest: 'a'.repeat(64) } }],
    });
    let observedStatus = statusFor(1, 1);
    let published = discoveryFor(1);
    const frame = () => (
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchWorkspace runtime={runtime} serviceStatus={observedStatus} shellState={{ ...shellState, discovery: published }} />
        </AppRouterProvider>
      </BcspI18nProvider>
    );
    const view = render(frame());
    const failures = () => view.container.querySelectorAll('.filter-panel__dictionary-options [role="alert"]').length;
    applyScope();
    await waitFor(() => { for (const field of fields) expect(screen.queryByText(field + ' publication 1')).not.toBeNull(); });
    expect(calls.splice(0).sort()).toEqual(fields);

    phase = 'blocked';
    observedStatus = statusFor(2, 2);
    view.rerender(frame());
    await waitFor(() => expect(failures()).toBe(6));
    expect(calls.splice(0).sort()).toEqual(fields);

    // Only discovery changes here. A stale version and the wrong target cannot populate this scope.
    phase = 'mixed';
    published = discoveryFor(2);
    view.rerender(frame());
    await waitFor(() => {
      expect([...calls].sort()).toEqual(fields);
      expect(failures()).toBe(2);
      expect(screen.queryByText('KEYWORD publication 2')).not.toBeNull();
    });
    expect(screen.queryByText('INSTRUCTOR publication 1')).toBeNull();
    expect(screen.queryByText('MEETING_LOCATION publication 2')).toBeNull();
    calls.length = 0;

    // One request is still in flight as the next same-version status poll arrives.
    phase = 'ready';
    observedStatus = statusFor(2, 3);
    view.rerender(frame());
    await waitFor(() => expect([...calls].sort()).toEqual(['INSTRUCTOR', 'MEETING_LOCATION']));
    await act(async () => finishDelayed());
    await waitFor(() => { for (const field of fields) expect(screen.queryByText(field + ' publication 2')).not.toBeNull(); });
    expect(calls.splice(0).sort()).toEqual(['EXAM_CODE', 'INSTRUCTOR', 'MEETING_LOCATION']);
    expect(failures()).toBe(0);
    observedStatus = statusFor(2, 4);
    view.rerender(frame());
    await act(async () => { await new Promise((done) => setTimeout(done, 220)); });
    expect(calls).toEqual([]);
  });

  it('moves through search, pagination, detail, and back without losing the output context', async () => {
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>()
      .mockResolvedValueOnce(response(1))
      .mockResolvedValueOnce(response(2));
    const courseDetail = vi.fn<ProductApiPort['courseDetail']>()
      .mockResolvedValue({ contractVersion: 3, course: {} } as CourseDetailResponseV1);
    const view = render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchWorkspace
            runtime={runtimeWith({ courseDetail, searchCourses })}
            serviceStatus={readyStatus}
            shellState={shellState}
          />
        </AppRouterProvider>
      </BcspI18nProvider>,
    );
    const output = view.container.querySelector<HTMLElement>('.bcsp-search-workspace__results')!;
    const outputHeading = view.container.querySelector<HTMLElement>('#bcsp-search-results-title')!;
    const scrollIntoView = vi.fn();
    Object.defineProperty(output, 'scrollIntoView', { configurable: true, value: scrollIntoView });

    expect(document.activeElement).not.toBe(outputHeading);
    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');
    await waitFor(() => expect(document.activeElement).toBe(outputHeading));

    fireEvent.click(screen.getByRole('button', { name: 'Next result page' }));
    await screen.findByText('Course results page 2');
    await waitFor(() => expect(document.activeElement).toBe(outputHeading));
    expect(searchCourses.mock.calls[1]?.[0].page).toEqual({ page: 2, pageSize: 25 });

    const detailTrigger = screen.getByRole('button', { name: 'Open course detail' });
    detailTrigger.focus();
    fireEvent.click(detailTrigger);
    await screen.findByRole('heading', { name: 'Resolved course detail' });
    await waitFor(() => expect(document.activeElement).toBe(outputHeading));

    fireEvent.click(screen.getByRole('button', { name: /Back/u }));
    await screen.findByText('Course results page 2');
    await waitFor(() => expect(document.activeElement).toBe(
      screen.getByRole('button', { name: 'Open course detail' }),
    ));
    expect(scrollIntoView).toHaveBeenCalledWith({ behavior: 'auto', block: 'start' });
  });

  it('traverses the same-path course entry and restores its exact list scroll and trigger', async () => {
    window.history.replaceState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    const courseDetail = vi.fn<ProductApiPort['courseDetail']>().mockRejectedValue(new Error('offline'));
    const scroll = vi.spyOn(window, 'scrollTo').mockImplementation(() => {});
    render(<BcspI18nProvider initialLocale="en-US"><AppRouterProvider>
      <main id="bcsp-workspace" tabIndex={-1}><SearchWorkspace runtime={runtimeWith({ searchCourses, courseDetail })}
        serviceStatus={readyStatus} shellState={shellState} /></main>
    </AppRouterProvider></BcspI18nProvider>);
    applyScope(); fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    const trigger = await screen.findByRole('button', { name: 'Open course detail' });
    trigger.focus();
    const entries = window.history.length;
    const listPosition = window.scrollY;
    fireEvent.click(trigger);
    await screen.findByRole('button', { name: 'Back to results' });
    expect(window.location.pathname).toBe('/');
    expect(window.history.length).toBe(entries + 1);
    expect(window.history.state).toMatchObject({ courseDetailEntry: true, listScroll: listPosition });
    act(() => window.history.back());
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Open course detail' })));
    expect(scroll).toHaveBeenCalledWith({ behavior: 'auto', left: 0, top: listPosition });
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it('offers Back to results and Retry when course detail fails, returning focus to its trigger', async () => {
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    const courseDetail = vi.fn<ProductApiPort['courseDetail']>().mockRejectedValue(
      new ProductClientError(500, {
        protocolVersion: 1,
        error: {
          code: 'INTERNAL_ERROR',
          messageKey: 'error.internal',
          traceId: 'trace-course-detail',
          details: [],
        },
      }),
    );
    const view = render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchWorkspace
            runtime={runtimeWith({ courseDetail, searchCourses })}
            serviceStatus={readyStatus}
            shellState={shellState}
          />
        </AppRouterProvider>
      </BcspI18nProvider>,
    );
    // The rail's dictionaries also raise alerts here (no filterOptions in this runtime).
    const output = view.container.querySelector<HTMLElement>('.bcsp-search-workspace__results')!;
    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');

    const trigger = screen.getByRole('button', { name: 'Open course detail' });
    trigger.focus();
    fireEvent.click(trigger);
    const alert = await within(output).findByRole('alert');
    expect(within(alert).getByText('Something went wrong. Please try again.')).toBeTruthy();
    expect(within(alert).getByRole('button', { name: 'Back to results' })).toBeTruthy();

    fireEvent.click(within(alert).getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(courseDetail).toHaveBeenCalledTimes(2));
    expect(courseDetail.mock.calls[1]?.[0]).toEqual(courseDetail.mock.calls[0]?.[0]);
    expect(courseDetail.mock.calls[1]?.[0]).toEqual({
      contractVersion: 3,
      key: { campus: 'NB', courseString: '01:198:211', term: '72026' },
    });

    const again = await within(output).findByRole('alert');
    fireEvent.click(within(again).getByRole('button', { name: 'Back to results' }));
    await screen.findByText('Course results page 1');
    expect(within(output).queryByRole('alert')).toBeNull();
    await waitFor(() => expect(document.activeElement).toBe(
      screen.getByRole('button', { name: 'Open course detail' }),
    ));
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it('retries a failed page change with the same page-2 request, not a new first page', async () => {
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>()
      .mockResolvedValueOnce(response(1))
      .mockRejectedValueOnce(new ProductClientError(500, {
        protocolVersion: 1,
        error: {
          code: 'INTERNAL_ERROR',
          messageKey: 'error.internal',
          traceId: 'trace-page-change',
          details: [],
        },
      }))
      .mockResolvedValueOnce(response(2));
    const view = render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchWorkspace
            runtime={runtimeWith({ searchCourses })}
            serviceStatus={readyStatus}
            shellState={shellState}
          />
        </AppRouterProvider>
      </BcspI18nProvider>,
    );
    const output = view.container.querySelector<HTMLElement>('.bcsp-search-workspace__results')!;
    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');

    fireEvent.click(screen.getByRole('button', { name: 'Next result page' }));
    const alert = await within(output).findByRole('alert');
    // The failed page change keeps page 1 on screen under the failure.
    expect(screen.getByText('Course results page 1')).toBeTruthy();
    fireEvent.click(within(alert).getByRole('button', { name: 'Retry' }));

    await screen.findByText('Course results page 2');
    expect(searchCourses).toHaveBeenCalledTimes(3);
    expect(searchCourses.mock.calls[1]?.[0].page).toEqual({ page: 2, pageSize: 25 });
    expect(searchCourses.mock.calls[2]?.[0]).toEqual(searchCourses.mock.calls[1]?.[0]);
    expect(within(output).queryByRole('alert')).toBeNull();
  });

  it('focuses the Section route heading when a retried request opens the Section', async () => {
    const sectionDetail = vi.fn<ProductApiPort['sectionDetail']>()
      .mockRejectedValueOnce(new TypeError('Failed to fetch'))
      .mockResolvedValueOnce({ contractVersion: 3, section: {}, variant: {} } as SectionDetailResponseV1);
    const view = render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath={`/sections/${TERM}/NB/12345`}>
          <SearchWorkspace
            runtime={runtimeWith({ sectionDetail })}
            serviceStatus={readyStatus}
            shellState={shellState}
          />
        </AppRouterProvider>
      </BcspI18nProvider>,
    );
    const route = view.container.querySelector<HTMLElement>("[data-detail-route='true']")!;
    const retry = within(await within(route).findByRole('alert')).getByRole('button', { name: 'Retry' });
    retry.focus();
    fireEvent.click(retry);

    expect(await within(route).findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    await waitFor(() => expect(document.activeElement).toBe(
      within(route).getByRole('heading', { level: 3, name: 'Section detail' }),
    ));
    expect(sectionDetail).toHaveBeenCalledTimes(2);
  });

  it('keeps the successful session across failures, every top-level page, and Section detail', async () => {
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>()
      .mockResolvedValueOnce(response(1))
      .mockRejectedValueOnce(new Error('synthetic search failure'))
      .mockResolvedValueOnce(response(2));
    const sectionDetail = vi.fn<ProductApiPort['sectionDetail']>().mockResolvedValue({
      contractVersion: 3,
      section: {},
      variant: {},
    } as SectionDetailResponseV1);
    const runtime = runtimeWith({ searchCourses, sectionDetail });

    function RouteHarness() {
      const { pathname } = useAppRouter();
      const courseRoute = pathname === '/' || pathname.startsWith('/sections/');
      return (
        <>
          <nav>
            <RouterLink to="/">Courses</RouterLink>
            <RouterLink to="/watch">Watch</RouterLink>
            <RouterLink to="/saved-views">Saved</RouterLink>
            <RouterLink to="/history">History</RouterLink>
            <RouterLink to="/settings">Settings</RouterLink>
          </nav>
          <main id="bcsp-workspace" tabIndex={-1}>
            {courseRoute ? (
              <SearchWorkspace
                runtime={runtime}
                serviceStatus={readyStatus}
                shellState={shellState}
              />
            ) : <p>Top-level page {pathname}</p>}
          </main>
        </>
      );
    }

    render(
      <BcspI18nProvider initialLocale="en-US">
        <AppRouterProvider initialPath="/">
          <SearchSessionProvider>
            <RouteHarness />
          </SearchSessionProvider>
        </AppRouterProvider>
      </BcspI18nProvider>,
    );

    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');

    fireEvent.change(screen.getByLabelText('Section indexes'), { target: { value: '54321' } });
    fireEvent.click(screen.getByRole('button', { name: 'Add Section indexes' }));
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    expect(await screen.findByRole('heading', { name: 'Search could not be completed' })).toBeTruthy();
    expect(screen.getByText('Course results page 1')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Next result page' }));
    await screen.findByText('Course results page 2');
    expect(searchCourses.mock.calls[2]?.[0].filters.values.sectionIndexes).toEqual([]);
    expect(searchCourses.mock.calls[2]?.[0].sort).toEqual({
      direction: 'DESCENDING',
      field: 'RELEVANCE',
    });

    const disclosure = screen.getByRole('button', { name: 'Toggle Section disclosure' });
    fireEvent.click(disclosure);
    expect(disclosure.getAttribute('aria-expanded')).toBe('true');
    let pageScroll = 176;
    vi.spyOn(globalThis, 'scrollY', 'get').mockImplementation(() => pageScroll);
    const scrollTo = vi.spyOn(globalThis, 'scrollTo').mockImplementation((options?: ScrollToOptions | number) => {
      if (typeof options === 'object' && options !== null) pageScroll = options.top ?? 0;
    });

    for (const [label, path] of [
      ['Watch', '/watch'],
      ['Saved', '/saved-views'],
      ['History', '/history'],
      ['Settings', '/settings'],
    ] as const) {
      fireEvent.click(screen.getByRole('link', { name: label }));
      await screen.findByText(`Top-level page ${path}`);
      fireEvent.click(screen.getByRole('link', { name: 'Courses' }));
      await screen.findByText('Course results page 2');
      expect(screen.getAllByText('54321').length).toBeGreaterThan(0);
      expect(screen.getByRole('button', { name: 'Toggle Section disclosure' })
        .getAttribute('aria-expanded')).toBe('true');
      await waitFor(() => expect(scrollTo).toHaveBeenCalledWith({ behavior: 'auto', left: 0, top: 176 }));
    }

    fireEvent.click(screen.getByRole('button', { name: 'Open Section detail' }));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    fireEvent.click(screen.getByRole('link', { name: /Back to course results/iu }));
    await screen.findByText('Course results page 2');
    expect(screen.getAllByText('54321').length).toBeGreaterThan(0);
    expect(screen.getByRole('button', { name: 'Toggle Section disclosure' })
      .getAttribute('aria-expanded')).toBe('true');
    expect(searchCourses).toHaveBeenCalledTimes(3);
    // Four page round-trips plus failure, pagination, and detail recovery can
    // exceed Vitest's 5s default on CI. Individual DOM waits keep their bounds.
  }, 15_000);
});

function renderBrowserRouted(runtime: ProductRuntimePort) {
  // No initialPath: the router reads and writes window.history like the product does.
  return render(
    <BcspI18nProvider initialLocale="en-US">
      <AppRouterProvider>
        <SearchSessionProvider>
          <main id="bcsp-workspace" tabIndex={-1}>
            <SearchWorkspace runtime={runtime} serviceStatus={readyStatus} shellState={shellState} />
          </main>
        </SearchSessionProvider>
      </AppRouterProvider>
    </BcspI18nProvider>,
  );
}

function resolvedSection() {
  return vi.fn<ProductApiPort['sectionDetail']>().mockResolvedValue({
    contractVersion: 3,
    section: {},
    variant: {},
  } as SectionDetailResponseV1);
}


describe('returning from Section detail through browser history', () => {
  const sectionPath = `/sections/${TERM}/NB/12345`;

  /** A runtime for the whole product shell (SharedApplication), skip link included. */
  function shellRuntime(product: Partial<ProductApiPort>): ProductRuntimePort {
    const uncalled = async () => {
      throw new Error('not used by this flow');
    };
    return {
      dispose() {},
      product: {
        catalogDiscovery: async () => discovery,
        courseDetail: uncalled,
        filterSchema: async () => SCHEMA,
        openSectionStatus: uncalled,
        openStatus: uncalled,
        searchCourses: uncalled,

        sectionDetail: uncalled,
        serviceStatus: async () => readyStatus,
        ...product,
      } as ProductApiPort,
      watch: {
        state: 'IDLE',
        lastContactAt: null,
        recovery: { phase: 'IDLE', attempt: 0, nextAttemptAt: null },
        connect: vi.fn(),
        disconnect: vi.fn(),
        send: vi.fn(() => '00000000-0000-4000-8000-000000000001'),
        subscribe: vi.fn(() => () => undefined),
        subscribeState: vi.fn(() => () => undefined),
        subscribeRecovery: vi.fn(() => () => undefined),
        subscribeContact: vi.fn(() => () => undefined),
      } as ProductRuntimePort['watch'],
    };
  }

  /** Opens a Section from the course results, then waits for its detail to load. */
  async function openLoadedSectionFromResults(searchCourses: ProductApiPort['searchCourses']) {
    const entriesOnResults = await openSectionFromResults(searchCourses);
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    return entriesOnResults;
  }

  afterEach(() => {
    cleanup();
    window.history.replaceState(null, '', '/');
  });

  it('steps back to the course results it was opened from without adding an entry', async () => {
    // A fresh entry with no forward entries, so history.length counts every push.
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    const sectionDetail = resolvedSection();
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail }));

    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');
    fireEvent.click(screen.getByRole('button', { name: 'Toggle Section disclosure' }));

    let pageScroll = 240;
    vi.spyOn(globalThis, 'scrollY', 'get').mockImplementation(() => pageScroll);
    const scrollTo = vi.spyOn(globalThis, 'scrollTo').mockImplementation((options?: ScrollToOptions | number) => {
      if (typeof options === 'object' && options !== null) pageScroll = options.top ?? 0;
    });
    const entriesOnResults = window.history.length;

    fireEvent.click(screen.getByRole('button', { name: 'Open Section detail' }));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    expect(window.location.pathname).toBe(sectionPath);
    expect(window.history.length).toBe(entriesOnResults + 1);
    pageScroll = 0;

    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull());
    expect(window.history.length).toBe(entriesOnResults + 1);
    await waitFor(() => expect(scrollTo).toHaveBeenLastCalledWith({ behavior: 'auto', left: 0, top: 240 }));
    expect(screen.getByText('Course results page 1')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Toggle Section disclosure' })
      .getAttribute('aria-expanded')).toBe('true');
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it('navigates from a directly opened Section address, then steps back from a Section opened in the app', async () => {
    // A directly opened address: an entry without router state and no forward entries.
    window.history.pushState(null, '', sectionPath);
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    const entriesOnDirectSection = window.history.length;

    // Nothing in this tab precedes the address, so Back adds the results entry.
    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    expect(window.location.pathname).toBe('/');
    expect(window.history.length).toBe(entriesOnDirectSection + 1);
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull());

    // A Section opened from those results returns by stepping back instead.
    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');
    const entriesOnResults = window.history.length;
    fireEvent.click(screen.getByRole('button', { name: 'Open Section detail' }));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    expect(window.history.length).toBe(entriesOnResults + 1);
    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull());
    expect(window.history.length).toBe(entriesOnResults + 1);
  });

  /** Searches, then opens the mocked result's Section from the course results. */
  async function openSectionFromResults(searchCourses: ProductApiPort['searchCourses']) {
    applyScope();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await screen.findByText('Course results page 1');
    const entriesOnResults = window.history.length;
    fireEvent.click(screen.getByRole('button', { name: 'Open Section detail' }));
    await waitFor(() => expect(window.location.pathname).toBe(sectionPath));
    expect(searchCourses).toHaveBeenCalledTimes(1);
    return entriesOnResults;
  }

  it('steps back once when Back to course results is activated twice before the browser moves', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openSectionFromResults(searchCourses);
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();
    const back = vi.spyOn(window.history, 'back');

    const backLink = screen.getByRole('link', { name: /Back to course results/u });
    fireEvent.click(backLink);
    fireEvent.click(backLink);
    expect(back).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull());
    expect(back).toHaveBeenCalledTimes(1);
    expect(window.history.length).toBe(entriesOnResults + 1);
    expect(screen.getByText('Course results page 1')).toBeTruthy();
  });

  it('lets Back to course results step back again after the page is shown from the back-forward cache', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    await openLoadedSectionFromResults(searchCourses);
    // The browser never reports the step back (no popstate), as when the page is
    // put in the back-forward cache instead.
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      const backLink = screen.getByRole('link', { name: /Back to course results/u });
      fireEvent.click(backLink);
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(1);
      window.dispatchEvent(new Event('pageshow'));
      // Shown again, the page waits for that step back no longer: its fallback is dropped too.
      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(window.location.pathname).toBe(sectionPath);
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(2);
      expect(window.location.pathname).toBe(sectionPath);
    } finally {
      vi.useRealTimers();
    }
  });

  it('steps back from the failure panel Back of a Section opened from the course results', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    const sectionDetail = vi.fn<ProductApiPort['sectionDetail']>()
      .mockRejectedValue(new TypeError('Failed to fetch'));
    const view = renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail }));
    const entriesOnResults = await openSectionFromResults(searchCourses);
    expect(window.history.length).toBe(entriesOnResults + 1);

    const route = view.container.querySelector<HTMLElement>("[data-detail-route='true']")!;
    const alert = await within(route).findByRole('alert');
    fireEvent.click(within(alert).getByRole('button', { name: 'Back' }));
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await waitFor(() => expect(view.container.querySelector("[data-detail-route='true']")).toBeNull());
    expect(window.history.length).toBe(entriesOnResults + 1);
    expect(screen.getByText('Course results page 1')).toBeTruthy();
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it('moves focus to the workspace from the skip link without a #fragment entry, so Back steps back once', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    const runtime = shellRuntime({ searchCourses, sectionDetail: resolvedSection() });
    render(
      <BcspI18nProvider initialLocale="en-US">
        <ProductRuntimeProvider state={{ status: 'READY', runtime }}>
          <SharedApplication />
        </ProductRuntimeProvider>
      </BcspI18nProvider>,
    );
    await screen.findByRole('button', { name: 'Apply' });
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    expect(window.history.length).toBe(entriesOnResults + 1);

    const workspace = document.getElementById('bcsp-workspace');
    if (workspace === null) throw new Error('Expected the shell workspace.');
    const scrollIntoView = vi.fn();
    Object.defineProperty(workspace, 'scrollIntoView', { configurable: true, value: scrollIntoView });
    const skipLink = screen.getByRole('link', { name: 'Skip to course workspace' });
    expect(skipLink.getAttribute('href')).toBe('#bcsp-workspace');
    skipLink.focus();
    // Enter on a focused link dispatches this same plain click; it is cancelled.
    expect(fireEvent.click(skipLink)).toBe(false);
    expect(document.activeElement).toBe(workspace);
    expect(scrollIntoView).toHaveBeenCalledWith({ behavior: 'auto', block: 'start' });
    // No #fragment navigation follows, now or later: the address and the entries stay.
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(window.location.hash).toBe('');
    expect(window.location.pathname).toBe(sectionPath);
    expect(window.history.length).toBe(entriesOnResults + 1);

    const back = vi.spyOn(window.history, 'back');
    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    expect(back).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull());
    expect(window.history.length).toBe(entriesOnResults + 1);
    expect(screen.getByText('Course results page 1')).toBeTruthy();
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it('never steps back past the course results from an older #fragment entry reached by traversal', async () => {
    // An earlier page, then a directly opened Section address (no router state).
    window.history.pushState(null, '', '/before');
    window.history.pushState(null, '', sectionPath);
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();

    // A #fragment entry on that address that the router did not write (typed into the
    // address bar, for example): it carries no router state either.
    const popstate = vi.fn();
    window.addEventListener('popstate', popstate);
    try {
      window.location.hash = 'details';
      await waitFor(() => expect(popstate).toHaveBeenCalledTimes(1));
      // Nothing precedes the address in the app, so Back adds the results entry.
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(window.location.pathname).toBe('/');
      await openSectionFromResults(searchCourses);

      // Jump two entries back (as from the browser's Back menu), past the results, to the
      // older fragment entry: the same address, with no router state of its own.
      window.history.go(-2);
      await waitFor(() => expect(popstate).toHaveBeenCalledTimes(2));
    } finally {
      window.removeEventListener('popstate', popstate);
    }
    expect(window.location.pathname).toBe(sectionPath);
    expect(window.location.hash).toBe('#details');

    // That entry was not opened from the results, so Back opens them instead of
    // stepping back through the entries before the Section address.
    const back = vi.spyOn(window.history, 'back');
    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    expect(back).not.toHaveBeenCalled();
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(window.location.pathname).toBe('/');
  });

  it('keeps where an entry was opened from when the router replaces it', async () => {
    window.history.pushState(null, '', '/');
    const replacedPath = `/sections/${TERM}/NB/54321`;

    function ReplaceProbe() {
      const { navigate, pathname, returnTo } = useAppRouter();
      return (
        <>
          <p>Route {pathname}</p>
          <button onClick={() => navigate(sectionPath)} type="button">Open</button>
          <button onClick={() => navigate(replacedPath, { replace: true })} type="button">Replace</button>
          <button onClick={() => returnTo('/')} type="button">Return</button>
        </>
      );
    }

    render(<AppRouterProvider><ReplaceProbe /></AppRouterProvider>);
    const entriesOnResults = window.history.length;
    fireEvent.click(screen.getByRole('button', { name: 'Open' }));
    fireEvent.click(screen.getByRole('button', { name: 'Replace' }));
    expect(window.location.pathname).toBe(replacedPath);
    expect(window.history.length).toBe(entriesOnResults + 1);

    fireEvent.click(screen.getByRole('button', { name: 'Return' }));
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    expect(await screen.findByText('Route /')).toBeTruthy();
    expect(window.history.length).toBe(entriesOnResults + 1);
  });

  it('opens the course results itself when the browser never reports the step back', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    // The entry to return to is gone, so the browser does nothing and reports nothing.
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      const backLink = screen.getByRole('link', { name: /Back to course results/u });
      fireEvent.click(backLink);
      act(() => {
        vi.advanceTimersByTime(1_499);
      });
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(1);
      expect(window.location.pathname).toBe(sectionPath);

      act(() => {
        vi.advanceTimersByTime(1);
      });
      expect(window.location.pathname).toBe('/');
      expect(window.history.length).toBe(entriesOnResults + 2);
      expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull();
      expect(screen.getByText('Course results page 1')).toBeTruthy();

      // Back works again: a Section opened from these results steps back once more.
      await act(async () => {
        fireEvent.click(screen.getByRole('button', { name: 'Open Section detail' }));
      });
      expect(window.location.pathname).toBe(sectionPath);
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(back).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('leaves the history alone once the page is hidden while a step back is pending', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    const pushState = vi.spyOn(window.history, 'pushState');
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(back).toHaveBeenCalledTimes(1);
      // The step back is replacing this document, or putting it in the back-forward cache.
      window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true }));
      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(pushState).not.toHaveBeenCalled();
      expect(window.location.pathname).toBe(sectionPath);
      expect(window.history.length).toBe(entriesOnResults + 1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('stops waiting once the browser reports the step back, adding no entry after it', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    const pushState = vi.spyOn(window.history, 'pushState');
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      // jsdom runs the traversal, and reports it with popstate, from timers: fake ones here.
      act(() => {
        vi.advanceTimersByTime(20);
      });
      expect(window.location.pathname).toBe('/');
      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      // A late fallback would push / once more. From the results entry that push replaces
      // the Section entry ahead of it, so history.length alone would not show it.
      expect(pushState).not.toHaveBeenCalled();
      expect(window.location.pathname).toBe('/');
      expect(window.history.length).toBe(entriesOnResults + 1);
      // The Section entry is still ahead of the results: the browser's Forward returns to it.
      window.history.forward();
      await act(async () => {
        vi.advanceTimersByTime(20);
      });
      expect(window.location.pathname).toBe(sectionPath);
    } finally {
      vi.useRealTimers();
    }
  });

  it('steps back again after the browser goes forward to the Section', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    const back = vi.spyOn(window.history, 'back');

    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    window.history.forward();
    await waitFor(() => expect(window.location.pathname).toBe(sectionPath));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();

    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    expect(back).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull());
    expect(window.history.length).toBe(entriesOnResults + 1);
    expect(screen.getByText('Course results page 1')).toBeTruthy();
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['null', null],
    ['a number', 0],
    ['a string', '/'],
    ['an array', ['/']],
    ['an array carrying the field', Object.assign(['/'], { bcspOpenedFrom: '/' })],
    ['an object without the field', {}],
    ['a field of another type', { bcspOpenedFrom: ['/'] }],
    ['another origin', { bcspOpenedFrom: '/watch' }],
  ] as const)('navigates instead of stepping back when the entry state is %s', async (_label, state) => {
    window.history.pushState(null, '', '/');
    window.history.pushState(state, '', sectionPath);
    const entriesOnSection = window.history.length;
    const back = vi.spyOn(window.history, 'back');
    renderBrowserRouted(runtimeWith({ sectionDetail: resolvedSection() }));
    expect(await screen.findByRole('heading', { name: 'Resolved section detail' })).toBeTruthy();

    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    expect(back).not.toHaveBeenCalled();
    expect(window.location.pathname).toBe('/');
    expect(window.history.length).toBe(entriesOnSection + 1);
  });

  it('navigates when the Navigation API reports no earlier entry to step back to', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    const back = vi.spyOn(window.history, 'back');
    const navigation = { canGoBack: true };
    Object.defineProperty(window, 'navigation', { configurable: true, value: navigation });
    try {
      // While the browser reports an earlier entry, Back steps back to it.
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(back).toHaveBeenCalledTimes(1);
      await waitFor(() => expect(window.location.pathname).toBe('/'));
      window.history.forward();
      await waitFor(() => expect(window.location.pathname).toBe(sectionPath));

      // No earlier entry (the session history dropped it, say): Back opens the results itself.
      navigation.canGoBack = false;
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(back).toHaveBeenCalledTimes(1);
      expect(window.location.pathname).toBe('/');
      expect(window.history.length).toBe(entriesOnResults + 2);
    } finally {
      Reflect.deleteProperty(window, 'navigation');
    }
  });

  it('waits longer when the Navigation API reports an earlier entry, so a late step back adds no entry', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    Object.defineProperty(window, 'navigation', { configurable: true, value: { canGoBack: true } });
    const stepBack = window.history.back.bind(window.history);
    // The browser has the entry but reports the step back only after 3 s (a busy page, say).
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => {
      setTimeout(stepBack, 3_000);
    });
    const pushState = vi.spyOn(window.history, 'pushState');
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(back).toHaveBeenCalledTimes(1);
      // The shorter wait, used without that report, has passed: Back still waits.
      act(() => {
        vi.advanceTimersByTime(1_500);
      });
      expect(pushState).not.toHaveBeenCalled();
      expect(window.location.pathname).toBe(sectionPath);

      // jsdom runs the traversal, and reports it with popstate, from timers: fake ones here.
      act(() => {
        vi.advanceTimersByTime(1_600);
      });
      expect(window.location.pathname).toBe('/');
      expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull();
      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(pushState).not.toHaveBeenCalled();
      expect(window.location.pathname).toBe('/');
      expect(window.history.length).toBe(entriesOnResults + 1);
    } finally {
      vi.useRealTimers();
      Reflect.deleteProperty(window, 'navigation');
    }
  });

  it('still opens the course results itself when that longer wait passes with no step back reported', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    Object.defineProperty(window, 'navigation', { configurable: true, value: { canGoBack: true } });
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      const backLink = screen.getByRole('link', { name: /Back to course results/u });
      fireEvent.click(backLink);
      act(() => {
        vi.advanceTimersByTime(4_999);
      });
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(1);
      expect(window.location.pathname).toBe(sectionPath);

      act(() => {
        vi.advanceTimersByTime(1);
      });
      expect(window.location.pathname).toBe('/');
      expect(window.history.length).toBe(entriesOnResults + 2);
      expect(screen.queryByRole('heading', { name: 'Resolved section detail' })).toBeNull();
    } finally {
      vi.useRealTimers();
      Reflect.deleteProperty(window, 'navigation');
    }
  });

  it.each([
    ['no canGoBack', {}],
    ['a canGoBack that is not a boolean', { canGoBack: 'true' }],
  ] as const)('keeps the shorter wait when the Navigation API has %s', async (_label, navigation) => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    await openLoadedSectionFromResults(searchCourses);
    Object.defineProperty(window, 'navigation', { configurable: true, value: navigation });
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
      expect(back).toHaveBeenCalledTimes(1);
      act(() => {
        vi.advanceTimersByTime(1_499);
      });
      expect(window.location.pathname).toBe(sectionPath);
      act(() => {
        vi.advanceTimersByTime(1);
      });
      expect(window.location.pathname).toBe('/');
    } finally {
      vi.useRealTimers();
      Reflect.deleteProperty(window, 'navigation');
    }
  });

  it('decides from the entry state it finds when the page is shown again from the back-forward cache', async () => {
    window.history.pushState(null, '', '/');
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue(response(1));
    renderBrowserRouted(runtimeWith({ searchCourses, sectionDetail: resolvedSection() }));
    const entriesOnResults = await openLoadedSectionFromResults(searchCourses);
    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    const backLink = screen.getByRole('link', { name: /Back to course results/u });
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(1);
      window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true }));
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
      // The entry still records the results it was opened from: Back steps back again.
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(2);

      window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true }));
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
      // Shown again on an entry without router state (written here directly), Back
      // follows that state, not anything seen before: it opens the results itself.
      window.history.replaceState(null, '');
      fireEvent.click(backLink);
      expect(back).toHaveBeenCalledTimes(2);
      expect(window.location.pathname).toBe('/');
      expect(window.history.length).toBe(entriesOnResults + 2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('drops a pending fallback when the router navigates first or unmounts', () => {
    window.history.pushState(null, '', '/');

    function FallbackProbe() {
      const { navigate, pathname, returnTo } = useAppRouter();
      return (
        <>
          <p>Route {pathname}</p>
          <button onClick={() => navigate('/')} type="button">Courses</button>
          <button onClick={() => navigate(sectionPath)} type="button">Open</button>
          <button onClick={() => navigate('/watch')} type="button">Watch</button>
          <button onClick={() => returnTo('/')} type="button">Return</button>
        </>
      );
    }

    const back = vi.spyOn(window.history, 'back').mockImplementation(() => undefined);
    const view = render(<AppRouterProvider><FallbackProbe /></AppRouterProvider>);
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    try {
      fireEvent.click(screen.getByRole('button', { name: 'Open' }));
      fireEvent.click(screen.getByRole('button', { name: 'Return' }));
      expect(back).toHaveBeenCalledTimes(1);
      // Another route is opened before the fallback is due.
      fireEvent.click(screen.getByRole('button', { name: 'Watch' }));
      const entriesOnWatch = window.history.length;
      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(window.location.pathname).toBe('/watch');
      expect(window.history.length).toBe(entriesOnWatch);

      fireEvent.click(screen.getByRole('button', { name: 'Courses' }));
      fireEvent.click(screen.getByRole('button', { name: 'Open' }));
      fireEvent.click(screen.getByRole('button', { name: 'Return' }));
      expect(back).toHaveBeenCalledTimes(2);
      const pushState = vi.spyOn(window.history, 'pushState');
      view.unmount();
      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(pushState).not.toHaveBeenCalled();
      expect(window.location.pathname).toBe(sectionPath);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('course entry identity and request lifetime', () => {
  it.each(['success', 'failure'])('ignores a late %s after a filter edit consumes the detail entry', async (outcome) => {
    window.history.pushState(null, '', '/before-edit');
    window.history.pushState(null, '', '/');
    let resolve!: (value: CourseDetailResponseV1) => void;
    let reject!: (reason: Error) => void;
    const courseDetail = vi.fn<ProductApiPort['courseDetail']>(() => new Promise((yes, no) => { resolve = yes; reject = no; }));
    renderBrowserRouted(runtimeWith({ searchCourses: async () => response(1), courseDetail }));
    applyScope(); fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Open course detail' }));
    await waitFor(() => expect(courseDetail).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole('checkbox', { name: 'Open' }));
    expect(courseDetail.mock.calls[0]?.[1]?.aborted).toBe(true);
    await act(async () => { if (outcome === 'success') resolve({ contractVersion: 3, course: response(1).items[0]! }); else reject(new Error('late')); });
    await screen.findByText('Course results page 1');
    await waitFor(() => expect(window.history.state?.courseDetailEntry).not.toBe(true));
    expect(screen.queryByRole('heading', { name: 'Resolved course detail' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Back to results' })).toBeNull();
    act(() => window.history.back()); await waitFor(() => expect(location.pathname).toBe('/before-edit'));
  });

  it('restores the second campus trigger for the same course number', async () => {
    const list = response(1); const item = list.items[0]!;
    const searchCourses = async () => ({ ...list, items: [item, { ...item, group: { ...item.group, key: { ...item.group.key, campus: 'NK' } } }] });
    render(<BcspI18nProvider initialLocale="en-US"><AppRouterProvider initialPath="/">
      <SearchWorkspace runtime={runtimeWith({ searchCourses, courseDetail: async () => ({ contractVersion: 3, course: item }) })}
        serviceStatus={readyStatus} shellState={shellState} />
    </AppRouterProvider></BcspI18nProvider>);
    applyScope(); fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    const button = await screen.findByRole('button', { name: 'Newark course detail' }); button.focus(); fireEvent.click(button);
    fireEvent.click(await screen.findByRole('button', { name: /Back to results/u }));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Newark course detail' })));
  });

  it.each(['browser', 'memory'])('restores the detail entry scroll after Section Back without moving focus (%s)', async (mode) => {
    window.history.replaceState(null, '', '/');
    let y = 80; vi.spyOn(globalThis, 'scrollY', 'get').mockImplementation(() => y);
    vi.spyOn(globalThis, 'scrollTo').mockImplementation((options?: ScrollToOptions | number) => {
      if (typeof options === 'object') y = options.top ?? 0;
    });
    let finish!: (value: CourseDetailResponseV1) => void;
    const payload: CourseDetailResponseV1 = { contractVersion: 3, course: response(1).items[0]! };
    const courseDetail = vi.fn<ProductApiPort['courseDetail']>().mockResolvedValueOnce(payload)
      .mockImplementationOnce(() => new Promise((yes) => { finish = yes; }));
    const runtime = runtimeWith({ searchCourses: async () => response(1), courseDetail, sectionDetail: resolvedSection() });
    render(<BcspI18nProvider initialLocale="en-US"><AppRouterProvider {...(mode === 'memory' ? { initialPath: '/' } : {})}>
      <a href="#bcsp-workspace">Skip fixture</a><main id="bcsp-workspace" tabIndex={-1}>
        <SearchWorkspace runtime={runtime} serviceStatus={readyStatus} shellState={shellState} />
      </main>
    </AppRouterProvider></BcspI18nProvider>);
    applyScope(); fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Open course detail' }));
    const section = await screen.findByRole('button', { name: 'Inspect Section' }); y = 442; fireEvent.click(section);
    await screen.findByRole('heading', { name: 'Resolved section detail' }); y = 71;
    fireEvent.click(screen.getByRole('link', { name: /Back to course results/u }));
    await waitFor(() => expect(courseDetail).toHaveBeenCalledTimes(2));
    const skip = screen.getByText('Skip fixture'); skip.focus();
    await act(async () => finish(payload));
    await screen.findByRole('heading', { name: 'Resolved course detail' });
    expect(document.activeElement).toBe(skip); expect(y).toBe(442);
  });

  it('discards a course marker belonging to the document before reload', async () => {
    window.history.replaceState({ courseDetailEntry: true, documentBootId: 'old-document', entryId: 1, listScroll: 47,
      key: { term: TERM, campus: 'NB', courseString: '01:198:211' } }, '', '/');
    const courseDetail = vi.fn<ProductApiPort['courseDetail']>();
    renderBrowserRouted(runtimeWith({ courseDetail }));
    await screen.findByRole('button', { name: 'Apply' });
    expect(courseDetail).not.toHaveBeenCalled(); expect(window.history.state?.courseDetailEntry).not.toBe(true);
  });
});
