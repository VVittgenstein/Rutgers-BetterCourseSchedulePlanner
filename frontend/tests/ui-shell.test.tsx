// @vitest-environment jsdom

import axe from 'axe-core';
import { globSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, within, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { lookupMessage } from '../src/ui/shared/i18n/contract';
import { BcspI18nProvider } from '../src/ui/shared/i18n/runtime';
import { SharedApplication } from '../src/ui/shared/SharedApplication';
import { ProductRuntimeProvider } from '../src/ui/shared/product';
import { PublicCompositionRoot } from '../src/ui/public/PublicCompositionRoot';
import { BCSP_SHELL_CSS, ShellStyles } from '../src/ui/shared/application';
import { ActionButton, BCSP_DESIGN_SYSTEM_CSS, DesignSystemStyles } from '../src/ui/shared/design-system';
import { SEARCH_WORKSPACE_CSS } from '../src/ui/shared/search';
import { FILTER_PANEL_CSS } from '../src/ui/shared/search/filters/FilterPanel';
import { SEARCH_RESULTS_CSS } from '../src/ui/shared/search/results';
import { WATCH_WORKSPACE_CSS, type WatchIntentPort } from '../src/ui/shared/watch';
import type {
  CatalogDiscoveryResponseV1,
  FilterSchemaV1,
  ProductApiPort,
  ProductRuntimePort,
  ServiceStatusV2,
} from '../src/ui/shared/product';

const BOOTSTRAP = {
  protocolVersion: 1,
  data: { sessionNonce: '10000000-0000-4000-8000-000000000001' },
};
const OBSERVED_AT = '2026-07-14T16:30:00.000Z';
const TERM = '72026';
const NEXT_TERM = '92026';
const FUTURE_TERM = '02027';

const filterSchema = JSON.parse(readFileSync(
  resolve(process.cwd(), '../crates/bcsp-contracts/tests/golden/filter-schema-v1.json'),
  'utf8',
)) as FilterSchemaV1;

function known(value: string) {
  return { knowledge: 'KNOWN', presence: { presence: 'PRESENT', value } } as const;
}

const paletteBlock = /:root\s*\{([^{}]*)\}/u.exec(BCSP_DESIGN_SYSTEM_CSS)?.[1] ?? '';
const rootTokens = new Map([...paletteBlock.matchAll(/--bcsp-([\w-]+):\s*([^;]+);/gu)]
  .map(([, name, value]) => [name!, value!.trim()] as const));

function token(name: string): string {
  const value = rootTokens.get(name);
  if (value === undefined) throw new Error('Missing palette token ' + name);
  const alias = /^var\(--bcsp-([\w-]+)\)$/u.exec(value);
  return alias ? token(alias[1]!) : value;
}

function rgb(name: string): number[] {
  // A slash denotes a translucent foreground composited over the named surface.
  const [foreground, base] = name.split('/');
  const value = token(foreground!);
  if (base !== undefined) {
    const rgba = /^rgba\(([\d., ]+)\)$/u.exec(value)?.[1]?.split(',').map(Number);
    if (rgba?.length !== 4) throw new Error('Expected an overlay for ' + name);
    const alpha = rgba[3]!;
    return rgb(base).map((background, channel) => rgba[channel]! * alpha + background * (1 - alpha));
  }
  if (!/^#[\da-f]{6}$/iu.test(value)) throw new Error('Expected an opaque color for ' + name);
  return value.slice(1).match(/../gu)!.map((hex) => Number.parseInt(hex, 16));
}

function luminance(name: string): number {
  const linear = rgb(name).map((channel) => {
    const value = channel / 255;
    return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * linear[0]! + 0.7152 * linear[1]! + 0.0722 * linear[2]!;
}

function contrast(left: string, right: string): number {
  const values = [luminance(left), luminance(right)];
  return (Math.max(...values) + 0.05) / (Math.min(...values) + 0.05);
}

function discovery(
  availability: CatalogDiscoveryResponseV1['status']['availability'] = 'CURRENT',
  targetCount = 2,
): CatalogDiscoveryResponseV1 {
  const point = {
    contentVersion: 7,
    observationId: '10000000-0000-4000-8000-000000000007',
    observedAt: OBSERVED_AT,
  } as const;
  const provenance = {
    observationId: point.observationId,
    observedAt: OBSERVED_AT,
    payloadDigest: 'a'.repeat(64),
    sourceId: 'rutgers-selector',
    sourceKind: 'SELECTOR',
  } as const;
  return {
    contractVersion: 1,
    observedAt: OBSERVED_AT,
    sources: [],
    coreCodeDictionaries: [],
    status: {
      availability,
      error: availability === 'UNAVAILABLE_NO_FIRST_SUCCESS'
        ? { class: 'TRANSPORT', code: 'DISCOVERY_UNAVAILABLE' }
        : null,
      isStale: availability !== 'CURRENT',
      lastSuccess: availability === 'UNAVAILABLE_NO_FIRST_SUCCESS' ? null : point,
      latestAttempt: point,
    },
    subjects: [],
    targets: Array.from({ length: targetCount }, (_, index) => ({
      campusLabel: known(index === 0
        ? 'New Brunswick'
        : index === 1 ? 'Newark' : `Published campus ${index + 1}`),
      key: {
        campus: index === 0 ? 'NB' : index === 1 ? 'NK' : `C${String(index + 1).padStart(3, '0')}`,
        term: TERM,
      },
      provenance,
      termLabel: known('Upstream term label must not render'),
    })),
  };
}

function hydratedDiscovery(version = 7): CatalogDiscoveryResponseV1 {
  const initial = discovery();
  const evidence = initial.targets.map(({ key }) => ({
    target: key, contentVersion: version,
    provenance: { observationId: '00000000-0000-4000-8000-000000000001', source: 'RUTGERS_CATALOG' as const,
      target: key, observedAt: OBSERVED_AT, payloadDigest: 'a'.repeat(64) },
  }));
  return { ...initial, coreCodeDictionaries: evidence.map((item) => ({ ...item, options: [] })),
    subjects: evidence.map((item) => ({ target: item.target, code: '198', label: known('Computer Science'),
      provenance: { kind: 'CATALOG' as const, contentVersion: item.contentVersion, catalog: item.provenance } })) };
}

function automaticTermSummaries(readyTargetCount: number, totalTargetCount: number) {
  return [
    { term: TERM, readyTargetCount, totalTargetCount },
    { term: NEXT_TERM, readyTargetCount: 0, totalTargetCount: 0 },
    { term: FUTURE_TERM, readyTargetCount: 0, totalTargetCount: 0 },
  ];
}

function serviceStatus(
  level: ServiceStatusV2['level'] = 'READY',
  availability: 'CURRENT' | 'STALE' | 'UNAVAILABLE' = 'CURRENT',
  targetCount = 2,
): ServiceStatusV2 {
  const targets = discovery('CURRENT', targetCount).targets.map(({ key }) => ({
    catalogContentVersion: availability === 'UNAVAILABLE' ? null : 7,
    error: null,
    lastCompleteAt: availability === 'UNAVAILABLE' ? null : OBSERVED_AT,
    nextRetryAt: availability === 'STALE' ? '2026-07-14T16:31:00.000Z' : null,
    primary: key.campus === 'NB',
    snapshotAvailability: availability === 'UNAVAILABLE' ? 'NO_COMPLETE_SNAPSHOT' as const : 'READY' as const,
    stage: availability === 'UNAVAILABLE' ? 'CATALOG_FETCH' as const : null,
    target: key,
    usable: availability !== 'UNAVAILABLE',
    workState: availability === 'STALE' ? 'RETRY_WAIT' as const
      : availability === 'UNAVAILABLE' ? 'RUNNING' as const : 'IDLE' as const,
  }));
  const readyTargetCount = targets.filter(({ usable }) => usable).length;
  return {
    contractVersion: 2,
    discovery: discovery(targetCount === 0 ? 'CURRENT' : availability === 'STALE'
      ? 'STALE_LAST_SUCCESS' : 'CURRENT', targetCount).status,
    issues: level === 'DEGRADED' ? [{
      code: 'SYNTHETIC_STALE', component: 'CATALOG', recovery: 'AUTOMATIC_RETRY',
      retryAt: '2026-07-14T16:31:00.000Z', severity: 'DEGRADED', target: targets[0]?.target ?? null,
    }] : [],
    level,
    observedAt: OBSERVED_AT,
    operations: availability === 'UNAVAILABLE' && targets[0] !== undefined ? [{
      target: targets[0].target,
      stage: 'CATALOG_FETCH',
      startedAt: OBSERVED_AT,
    }] : [],
    runtime: 'PUBLIC',
    termWindow: {
      currentTerm: TERM,
      nextTerm: NEXT_TERM,
      visibleTerms: [
        { term: TERM, relativeOffset: 0, publication: targetCount > 0 ? 'PUBLISHED' : 'UNPUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
        { term: NEXT_TERM, relativeOffset: 1, publication: 'UNPUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
        { term: FUTURE_TERM, relativeOffset: 2, publication: 'UNPUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
      ],
    },
    automaticTermSummaries: automaticTermSummaries(readyTargetCount, targetCount || 3),
    targets,
  };
}

function runtimeWith(
  catalog: ProductApiPort['catalogDiscovery'],
  schema: ProductApiPort['filterSchema'] = async () => filterSchema,
  status: ProductApiPort['serviceStatus'] = async () => serviceStatus(),
  overrides: Partial<ProductApiPort> = {},
): ProductRuntimePort {
  const uncalled = async () => {
    throw new Error('not used by the shell foundation');
  };
  return {
    dispose: vi.fn(),
    product: {
      catalogDiscovery: catalog,
      courseDetail: uncalled,
      filterSchema: schema,
      openSectionStatus: uncalled,
      openStatus: uncalled,
      serviceStatus: status,
      searchCourses: uncalled,

      sectionDetail: uncalled,
      ...overrides,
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
    },
  };
}

function renderShell(runtime: ProductRuntimePort, locale = 'en-US') {
  return render(
    <PublicCompositionRoot
      localeSource={{ languages: [locale] }}
      product={{ bootstrap: BOOTSTRAP, runtimeFactory: () => runtime }}
    />,
  );
}

afterEach(() => {
  cleanup();
  document.documentElement.lang = '';
  vi.restoreAllMocks();
});

describe('P7.2 responsive product shell', () => {
  it('renders a truthful loading state while both shell resources are pending', async () => {
    const pending = new Promise<CatalogDiscoveryResponseV1>(() => undefined);
    renderShell(runtimeWith(
      async () => pending,
      undefined,
      async () => serviceStatus('INITIALIZING', 'UNAVAILABLE', 0),
    ));

    expect(await screen.findByRole('heading', { name: 'Opening the catalog console' })).toBeTruthy();
    expect(document.querySelector('[data-state="loading"]')).not.toBeNull();
    expect(screen.getByText('Preparing course data', { selector: '.bcsp-service-status__headline' })).toBeTruthy();
    expect(screen.getByText('Starting the local service')).toBeTruthy();
    expect(screen.getByRole('progressbar', {
      name: 'Overall course data loading progress',
    })).toBeTruthy();
  });

  it('renders current metrics and lets native controls select published targets', async () => {
    const view = renderShell(runtimeWith(async () => discovery()));

    const term = await screen.findByRole('radio', { name: /Summer 2026/u }) as HTMLInputElement;
    const newark = screen.getByRole('checkbox', { name: /NK/u }) as HTMLInputElement;
    const newBrunswick = screen.getByRole('checkbox', { name: /NB/u }) as HTMLInputElement;
    expect(term.checked).toBe(true);
    expect(newBrunswick.checked).toBe(false);
    expect(newark.checked).toBe(false);
    fireEvent.click(newark);
    fireEvent.click(newBrunswick);
    expect(newark.checked).toBe(true);
    expect(newBrunswick.checked).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));

    expect(view.container.querySelectorAll('[data-filter-row]')).toHaveLength(16);
    expect(screen.getByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeTruthy();
    expect([...view.container.querySelectorAll('.bcsp-service-status__counts div')]
      .map((row) => [row.querySelector('dt')?.textContent, row.querySelector('dd')?.textContent]))
      .toEqual([[TERM, '2/2'], [NEXT_TERM, '0/0'], [FUTURE_TERM, '0/0']]);
    expect(screen.getByRole('group', { name: 'Interface language' })).toBeTruthy();
    expect(screen.queryByRole('link', { name: /Sections/u })).toBeNull();
    expect(screen.getAllByRole('link', { name: /Courses|Watch desk/u })).toHaveLength(2);
    const status = screen.getByRole('region', { name: 'System status' });
    expect(status.closest('.bcsp-workspace__heading')).not.toBeNull();

    const accessibility = await axe.run(view.baseElement, {
      rules: { 'color-contrast': { enabled: false } },
    });
    expect(accessibility.violations).toEqual([]);
  }, 15_000);

  it('reports partial target readiness without claiming that all data is ready', async () => {
    const complete = serviceStatus('PARTIALLY_READY', 'CURRENT', 2);
    const second = complete.targets[1]!;
    const partial: ServiceStatusV2 = {
      ...complete,
      automaticTermSummaries: automaticTermSummaries(1, 2),
      targets: [complete.targets[0]!, {
        ...second,
        catalogContentVersion: null,
        lastCompleteAt: null,
        snapshotAvailability: 'NO_COMPLETE_SNAPSHOT',
        stage: 'CATALOG_FETCH',
        usable: false,
        workState: 'RETRY_WAIT',
      }],
    };
    renderShell(runtimeWith(async () => discovery(), undefined, async () => partial));

    expect(await screen.findByText(
      /Summer 2026 · Partially available 1\/2/u,
      { selector: '.bcsp-service-status__headline' },
    )).toBeTruthy();
    expect(screen.queryByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeNull();
    expect(screen.queryByText('Loading is incomplete; retrying')).toBeNull();
    expect(screen.getByText('1/2', { selector: '.bcsp-service-status__counts dd' })).toBeTruthy();
    expect(document.querySelector('.bcsp-service-status')?.hasAttribute('data-expanded')).toBe(false);
  });

  it('expands a retained ready snapshot when the service connection is interrupted', async () => {
    const statusRequest = vi.fn<ProductApiPort['serviceStatus']>()
      .mockResolvedValueOnce(serviceStatus())
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValue(serviceStatus());
    renderShell(runtimeWith(async () => discovery(), undefined, statusRequest));

    expect(await screen.findByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeTruthy();
    globalThis.dispatchEvent(new Event('online'));

    expect(await screen.findByText(
      'Service connection interrupted',
      { selector: '.bcsp-service-status__headline' },
    )).toBeTruthy();
    expect(screen.getByText(
      'Service connection interrupted',
      { selector: '.bcsp-service-status__diagnostics p' },
    )).toBeTruthy();
    expect(screen.queryByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeNull();
    const retry = screen.getByRole('button', { name: 'Retry' });
    // Recovery sits in the card's first row, not inside the collapsed diagnostics.
    expect(retry.closest('details:not([open])')).toBeNull();
    expect(retry.closest('.bcsp-service-status__lead')).not.toBeNull();
    // The headline describes it, which tells it apart from a page panel's Retry.
    expect(screen.getByRole('button', { name: 'Retry', description: 'Service connection interrupted' }))
      .toBe(retry);

    const card = document.getElementById('bcsp-system-status');
    if (card === null) throw new Error('Expected the status card.');
    expect(card.hasAttribute('data-expanded')).toBe(true);
    const requestsBeforeRetry = statusRequest.mock.calls.length;
    retry.focus();
    fireEvent.click(retry);
    // Retry leaves with the interruption; keyboard focus stays in the card, not on <body>.
    expect(document.activeElement).toBe(card);
    // Reconnecting shows the retained snapshot at once; only `connected` proves the
    // retried request succeeded.
    await waitFor(() => expect(card.getAttribute('data-connection')).toBe('connected'));
    expect(await screen.findByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeTruthy();
    expect(statusRequest.mock.calls.length).toBeGreaterThan(requestsBeforeRetry);
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
    expect(document.activeElement).toBe(card);
  });

  it('returns the card to interrupted with Retry when the retried status request fails again', async () => {
    const statusRequest = vi.fn<ProductApiPort['serviceStatus']>()
      .mockResolvedValueOnce(serviceStatus())
      .mockRejectedValue(new Error('offline'));
    renderShell(runtimeWith(async () => discovery(), undefined, statusRequest));

    expect(await screen.findByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeTruthy();
    globalThis.dispatchEvent(new Event('online'));
    const card = document.getElementById('bcsp-system-status');
    if (card === null) throw new Error('Expected the status card.');
    await waitFor(() => expect(card.getAttribute('data-connection')).toBe('interrupted'));

    const retry = screen.getByRole('button', { name: 'Retry' });
    const requestsBeforeRetry = statusRequest.mock.calls.length;
    retry.focus();
    fireEvent.click(retry);
    expect(card.getAttribute('data-connection')).toBe('connecting');
    expect(document.activeElement).toBe(card);

    await waitFor(() => expect(card.getAttribute('data-connection')).toBe('interrupted'));
    expect(statusRequest.mock.calls.length).toBeGreaterThan(requestsBeforeRetry);
    expect(screen.getByText(
      'Service connection interrupted',
      { selector: '.bcsp-service-status__headline' },
    )).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Retry' }).closest('.bcsp-service-status__lead')).not.toBeNull();
    expect(document.activeElement).toBe(card);
  });

  it('offers one Retry when the product runtime cannot start: the page panel, not the status card', async () => {
    render(
      <PublicCompositionRoot
        localeSource={{ languages: ['en-US'] }}
        product={{
          bootstrap: BOOTSTRAP,
          runtimeFactory: () => {
            throw new Error('runtime unavailable');
          },
        }}
      />,
    );

    expect(await screen.findByRole('heading', { name: 'Planner could not start' })).toBeTruthy();
    const card = screen.getByRole('region', { name: 'System status' });
    expect(card.getAttribute('data-connection')).toBe('interrupted');
    expect(card.querySelector('.bcsp-service-status__retry')).toBeNull();
    const retries = screen.getAllByRole('button', { name: 'Retry' });
    expect(retries).toHaveLength(1);
    expect(retries[0]?.closest('.bcsp-state-panel')).not.toBeNull();
  });

  it('distinguishes stale, valid-empty, and request-error states without fallback data', async () => {
    const stale = renderShell(runtimeWith(
      async () => discovery('STALE_LAST_SUCCESS'),
      undefined,
      async () => serviceStatus('DEGRADED', 'STALE'),
    ));
    expect(await screen.findByText('2/2', { selector: '.bcsp-service-status__counts dd' })).toBeTruthy();
    expect(screen.getAllByText(/Ready 2\/2 · Retry scheduled/u).length)
      .toBeGreaterThan(0);
    expect(screen.queryByText('All course data is ready', { selector: '.bcsp-service-status__headline' })).toBeNull();
    expect(screen.getAllByText(/Refresh failed; retry scheduled/u).length).toBeGreaterThan(0);
    expect(document.querySelector('.bcsp-service-status')?.hasAttribute('data-expanded')).toBe(true);
    stale.unmount();

    const empty = renderShell(runtimeWith(
      async () => discovery('CURRENT', 0),
      undefined,
      async () => serviceStatus('INITIALIZING', 'UNAVAILABLE', 0),
    ));
    expect(await screen.findByRole('heading', { name: 'Search courses' })).toBeTruthy();
    expect(screen.getAllByRole('radio', { name: /Summer 2026|Fall 2026|Winter 2027/u })).toHaveLength(3);
    expect(document.querySelector('.query-scope')?.textContent).toContain('Not loaded 0/3');
    expect(screen.getByRole('button', { name: 'Apply' }).hasAttribute('disabled')).toBe(true);
    expect(document.querySelector('.bcsp-service-status')?.hasAttribute('data-expanded')).toBe(false);
    empty.unmount();

    const catalogDiscovery = vi.fn<ProductApiPort['catalogDiscovery']>()
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValue(discovery());
    renderShell(runtimeWith(catalogDiscovery));
    expect(await screen.findByRole('alert')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(screen.getByRole('radio', { name: /Summer 2026/u })).toBeTruthy());
    expect(catalogDiscovery.mock.calls.length).toBeGreaterThanOrEqual(2);
  });

  it('introduces a Section route with its own text and the Section identity, not the course search intro', async () => {
    window.history.replaceState(null, '', `/sections/${TERM}/NB/12345`);
    try {
      const sectionDetail = vi.fn<ProductApiPort['sectionDetail']>(() => new Promise(() => undefined));
      renderShell(runtimeWith(async () => discovery(), undefined, async () => serviceStatus(), { sectionDetail }));

      await waitFor(() => expect(document.querySelector('.bcsp-search-workspace__route-meta')?.textContent).toBe('Summer 2026 · NB · 12345'));
      expect(document.getElementById('bcsp-workspace-title')?.textContent).toBe('Section detail');
      expect(document.querySelector('.bcsp-workspace__intro')?.textContent).toBe(
        'Catalog details, meeting times, and live availability for one Section. Add it to the watch list here, or go back to the course results.',
      );
      expect(document.body.textContent).not.toContain('Pick a term and campus');
      expect(document.body.textContent).not.toContain('/sections/term/campus/index');
    } finally {
      window.history.replaceState(null, '', '/');
    }
  });

  it('measures the desktop rail from its document position, only while its workspace is visible', async () => {
    const view = renderShell(runtimeWith(async () => discovery()));
    await screen.findByRole('heading', { name: 'Filters' });
    const workspace = view.container.querySelector<HTMLElement>('[data-search-mode="courses"]')!;
    const rail = workspace.querySelector<HTMLElement>('.bcsp-search-workspace__filters')!;
    rail.style.top = '64px';
    const rect = vi.spyOn(workspace, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 156, 900, 500));
    fireEvent.resize(window);
    expect(workspace.style.getPropertyValue('--bcsp-rail-offset')).toBe('92px');
    rect.mockClear();
    fireEvent.scroll(window);
    expect(rect).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('link', { name: /Watch desk/u }));
    await waitFor(() => expect(workspace.closest('[hidden]')).toBeTruthy());
    fireEvent.resize(window);
    expect(rect).not.toHaveBeenCalled();
    rect.mockReturnValue(new DOMRect(0, 100, 900, 500));
    fireEvent.click(screen.getByRole('link', { name: /Courses/u }));
    await waitFor(() => expect(workspace.style.getPropertyValue('--bcsp-rail-offset')).toBe('36px'));
  });

  it('returns from the result header to the filter heading without submitting or changing the route', async () => {
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue({
      contractVersion: 3,
      items: [{
        explanation: { outcome: 'MATCH', reasons: [] },
        group: { key: { term: TERM, campus: 'NB', courseString: '01:198:111' }, variantKeys: [] },
        variants: [],
      }],
      page: { page: 1, pageSize: 25, total: 1, totalPages: 1 },
    });
    renderShell(runtimeWith(async () => discovery(), undefined, undefined, { searchCourses }));
    fireEvent.click(await screen.findByRole('checkbox', { name: /NB/u }));
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    const edit = await screen.findByText('Edit filters', { selector: '.search-results__header a' });
    const rail = screen.getByRole('region', { name: 'Filters' });
    const scroll = vi.fn();
    rail.scrollIntoView = scroll;
    rail.scrollTop = 200;
    const before = window.location.href;
    fireEvent.click(edit);
    expect(rail.scrollTop).toBe(0);
    expect(document.activeElement).toBe(screen.getByRole('heading', { name: 'Filters' }));
    expect(scroll).toHaveBeenCalledWith({ behavior: 'auto', block: 'start' });
    expect(window.location.href).toBe(before);
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it('switches the rail primary action between applying a candidate range and searching', async () => {
    renderShell(runtimeWith(async () => discovery()));
    const campus = await screen.findByRole('checkbox', { name: /NB/u });
    fireEvent.click(campus);
    const primary = () => document.querySelector('.bcsp-search-workspace__filters .bcsp-action--accent');
    expect(primary()).toBe(screen.getByRole('button', { name: 'Apply' }));
    expect(screen.getByRole('button', { name: 'Search' }).classList.contains('bcsp-action--accent')).toBe(false);
    fireEvent.click(primary()!);
    await waitFor(() => expect(primary()).toBe(screen.getByRole('button', { name: 'Search' })));
    fireEvent.click(screen.getByRole('checkbox', { name: /NK/u }));
    expect(primary()).toBe(screen.getByRole('button', { name: 'Apply' }));
    expect(document.querySelectorAll('.bcsp-search-workspace__filters .bcsp-action--accent:not(:disabled)')).toHaveLength(1);
  });

  it('keeps the submitted Course result state while visiting Watch and returning', async () => {
    const searchCourses = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue({
      contractVersion: 3,
      items: [],
      page: { page: 1, pageSize: 25, total: 0, totalPages: 0 },
    });
    renderShell(runtimeWith(
      async () => discovery(),
      undefined,
      async () => serviceStatus(),
      { searchCourses },
    ));

    await screen.findByText('All course data is ready', { selector: '.bcsp-service-status__headline' });
    fireEvent.click(screen.getByRole('checkbox', { name: /NB/u }));
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    expect(await screen.findByRole('heading', { name: 'No matching records' })).toBeTruthy();
    expect(searchCourses).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('link', { name: /Watch desk/u }));
    await waitFor(() => expect(
      screen.getByRole('link', { name: /Watch desk/u }).getAttribute('aria-current'),
    ).toBe('page'));
    expect(screen.queryByRole('heading', { name: 'No matching records' })).toBeNull();

    fireEvent.click(screen.getByRole('link', { name: /Courses/u }));
    expect(await screen.findByRole('heading', { name: 'No matching records' })).toBeTruthy();
    expect(searchCourses).toHaveBeenCalledTimes(1);
  });

  it.each(['PUBLIC', 'LOCAL'] as const)('starts only watchable selections from the %s term window', async (mode) => {
    const base = serviceStatus();
    const visibleTerms: ServiceStatusV2['termWindow']['visibleTerms'] = mode === 'PUBLIC'
      ? base.termWindow.visibleTerms
      : [
          { term: '02026', relativeOffset: -2, publication: 'PUBLISHED', autoManaged: false, manualPullAllowed: true, watchable: false },
          { term: '12026', relativeOffset: -1, publication: 'PUBLISHED', autoManaged: false, manualPullAllowed: true, watchable: false },
          ...base.termWindow.visibleTerms,
        ];
    const status = { ...base, runtime: mode, termWindow: { ...base.termWindow, visibleTerms } };
    let snapshot = status;
    const port = runtimeWith(async () => discovery(), undefined, async () => snapshot);
    const runtime = { ...port, watch: { ...port.watch, state: 'OPEN' as const } };
    const submitBatch = vi.fn<NonNullable<WatchIntentPort['submitBatch']>>().mockResolvedValue({
      outcome: 'COMMITTED', maximum: null, snapshot: null,
    });
    const watchIntent: WatchIntentPort = {
      read: async () => ({ generation: 1, entries: [] }), submit: vi.fn(), submitBatch,
    };
    const initialSelectedSections = ['02026', '12026', TERM, NEXT_TERM, FUTURE_TERM].map((term, index) => ({
      term, campus: 'NB', index: String(10001 + index),
    }));
    render(<BcspI18nProvider initialLocale="en-US">
      <ProductRuntimeProvider state={{ status: 'READY', runtime }}>
        <SharedApplication experience={{ initialSelectedSections, watchIntent: mode === 'LOCAL' ? watchIntent : undefined }} />
      </ProductRuntimeProvider>
    </BcspI18nProvider>);
    await screen.findByRole('heading', { name: 'Filters' });
    fireEvent.click(screen.getByRole('link', { name: /Watch desk/u }));
    const row = (index: string) => within(screen.getByRole('link', { name: index }).closest('li')!);
    for (const index of ['10001', '10002']) {
      expect(row(index).getByText('Outside watch range').dataset.state).toBe('OUT_OF_RANGE');
      expect(row(index).getByRole('button', { name: 'Remove' }).hasAttribute('disabled')).toBe(false);
    }
    expect(row('10005').queryByText('Outside watch range')).toBeNull();

    // A status poll can change eligibility without changing the current or next term IDs.
    snapshot = { ...status, termWindow: { ...status.termWindow, visibleTerms: visibleTerms.map((term) =>
      term.relativeOffset === 2 ? { ...term, watchable: false } : term) } };
    await act(async () => { window.dispatchEvent(new Event('online')); });
    expect(row('10005').getByText('Outside watch range')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Start selected · 2' })).toBeTruthy();
    snapshot = status;
    await act(async () => { window.dispatchEvent(new Event('online')); });
    const start = screen.getByRole('button', { name: 'Start selected · 3' });
    await act(async () => { fireEvent.click(start); });
    const expected = initialSelectedSections.slice(2);
    if (mode === 'LOCAL') {
      expect(submitBatch.mock.calls[0]?.[0].map(({ section }) => section)).toEqual(expected);
    } else {
      expect(runtime.watch.send).toHaveBeenCalledWith({
        type: 'START_WATCH', items: expected.map((sectionKey) => ({ sectionKey, policy: expect.any(Object) })),
      });
    }
    fireEvent.click(screen.getByRole('link', { name: /Courses/u }));
  });

  it('renders the Rust V2 term summaries, operation and diagnostic code', async () => {
    const status: ServiceStatusV2 = JSON.parse(readFileSync(resolve(process.cwd(), '../crates/bcsp-contracts/tests/golden/service-status-v2.json'), 'utf8'));
    const original = structuredClone(status);
    renderShell(runtimeWith(async () => discovery(), undefined, async () => status));
    await screen.findByRole('heading', { name: 'Filters' });
    const card = screen.getByRole('region', { name: 'System status' });
    expect(card.querySelector('.bcsp-service-status__operation')?.textContent).toContain('Loading the course catalog');
    expect([...card.querySelectorAll('dd')].map((dd) => dd.textContent)).toEqual(
      status.automaticTermSummaries.map(({ readyTargetCount, totalTargetCount }) => `${readyTargetCount}/${totalTargetCount}`),
    );
    expect(card.querySelector('details')?.textContent).toContain('OPEN_UPSTREAM_TRANSPORT');
    expect(screen.getByRole('radio', { name: /Spring 2026/u })).toBeTruthy();
    expect(status).toEqual(original);
  });

  it('shares the first catalog snapshot and consumes only a valid embedded public schema', async () => {
    const fetchSchema = vi.fn(async () => filterSchema);
    let version = 7;
    const catalog = vi.fn(async () => hydratedDiscovery(version));
    const status = vi.fn(async () => {
      const snapshot = serviceStatus();
      return { ...snapshot, targets: snapshot.targets.map((target) => ({ ...target, catalogContentVersion: version })) };
    });
    const runtime = runtimeWith(catalog, fetchSchema, status);
    const tree = (embedded: unknown) => <PublicCompositionRoot localeSource={{ languages: ['en-US'] }}
      product={{ bootstrap: { ...BOOTSTRAP, data: { ...BOOTSTRAP.data, filterSchema: embedded } }, runtimeFactory: () => runtime }} />;
    const view = render(tree(filterSchema));
    await screen.findByRole('heading', { name: 'Filters' });
    expect(fetchSchema).not.toHaveBeenCalled();
    await act(async () => { window.dispatchEvent(new Event('online')); });
    expect(status.mock.calls.length).toBeGreaterThan(1);
    expect(catalog).toHaveBeenCalledTimes(1);
    version++;
    await act(async () => { window.dispatchEvent(new Event('online')); });
    await waitFor(() => expect(catalog).toHaveBeenCalledTimes(2));
    view.unmount();
    render(tree({ contractVersion: 3, fields: [{ stableId: 'FLT-C01' }] }));
    await screen.findByRole('heading', { name: 'Filters' });
    expect(fetchSchema).toHaveBeenCalledTimes(1);
  });

  it.each(['new ready campus', 'missing subjects', 'missing dictionary', 'old dictionary version'])(
    'hydrates incomplete first catalog evidence: %s', async (scenario) => {
      const original = discovery();
      const make = (campus: string) => {
        const target = { term: TERM, campus };
        return { target, contentVersion: 7, provenance: { source: 'RUTGERS_CATALOG' as const, target,
          observedAt: OBSERVED_AT, observationId: '00000000-0000-4000-8000-000000000001', payloadDigest: 'a'.repeat(64) } };
      };
      const all = ['NB','NK'].map(make);
      const first = scenario === 'new ready campus' ? all.slice(0, 1) : all;
      const catalog = vi.fn(async () => ({ ...original, coreCodeDictionaries: (scenario === 'missing dictionary' ? first.slice(0, 1) : first)
        .map((item) => ({ ...item, contentVersion: scenario === 'old dictionary version' ? 6 : 7, options: [] })),
        subjects: (scenario === 'missing subjects' ? first.slice(0, 1) : first).map((item) => ({ target: item.target, code: '198', label: known('CS'),
          provenance: { kind: 'CATALOG' as const, contentVersion: 7, catalog: item.provenance } })) }));
      renderShell(runtimeWith(catalog));
      await waitFor(() => expect(catalog).toHaveBeenCalledTimes(2));
    },
  );

  it.each(['order', 'encoding', 'neutral', 'normalization', 'chip order', 'validation'])(
    'falls back exactly once when embedded schema changes %s', async (change) => {
      const mutated = structuredClone(filterSchema);
      const fields = [...mutated.fields];
      if (change === 'order') fields.reverse();
      else {
        const first = fields[0]!;
        const changes = { encoding: { queryEncoding: 'EXACT_ANY' }, neutral: { canonicalNeutral: { kind: 'JSON', value: [] } },
          normalization: { normalization: ['TRIM'] }, 'chip order': { chipOrder: 40 }, validation: { validation: ['REQUIRED'] } };
        Object.assign(first, changes[change as keyof typeof changes]);
      }
      const schemaRequest = vi.fn(async () => filterSchema);
      const runtime = runtimeWith(async () => discovery(), schemaRequest);
      render(<PublicCompositionRoot product={{ bootstrap: { ...BOOTSTRAP, data: { ...BOOTSTRAP.data, filterSchema: { ...mutated, fields } } }, runtimeFactory: () => runtime }} />);
      await screen.findByRole('heading', { name: 'Filters' });
      expect(schemaRequest).toHaveBeenCalledTimes(1);
    },
  );

  it('announces only the interruption or service level while both visible term descriptions track progress', async () => {
    const base = serviceStatus('PARTIALLY_READY', 'CURRENT', 3);
    let state = { ...base, automaticTermSummaries: automaticTermSummaries(1, 3) };
    const view = renderShell(runtimeWith(async () => discovery(), undefined, async () => state));
    await screen.findByRole('heading', { name: 'Filters' });
    const live = view.container.querySelector('.bcsp-service-status [role="status"]')!;
    const mutations = vi.fn(); const observer = new MutationObserver(mutations);
    observer.observe(live, { subtree: true, characterData: true, childList: true });
    try {
      state = { ...state, automaticTermSummaries: automaticTermSummaries(2, 3) };
      await act(async () => { window.dispatchEvent(new Event('online')); });
      expect(mutations).not.toHaveBeenCalled();
      expect(view.container.querySelector('.bcsp-service-status__headline')?.textContent).toContain('Partially available 2/3');
      expect(view.container.querySelector('[data-scope-cell="term-0"]')?.textContent).toContain('Partially available 2/3');
      state = { ...state, level: 'DEGRADED' };
      await act(async () => { window.dispatchEvent(new Event('online')); });
      expect(live.textContent).toBe('Course service degraded'); expect(mutations).toHaveBeenCalledTimes(1);
    } finally { observer.disconnect(); }
  });

  it('keeps dictionaries across submit and paging, and compares the draft against the displayed query', async () => {
    const options = vi.fn<ProductApiPort['filterOptions']>(async ({ field, term, campuses }) => ({
      contractVersion: 3, field, options: [{ value: '100', label: '100' }], truncated: false,
      targetVersions: campuses.map((campus) => ({ target: { term, campus }, contentVersion: 7 })),
    }));
    const search = vi.fn<ProductApiPort['searchCourses']>(async (request) => ({
      contractVersion: 3, page: { ...request.page, total: 4450, totalPages: 178 },
      items: [{ group: { key: { term: TERM, campus: 'NB', courseString: '01:198:111' }, variantKeys: [] },
        explanation: { outcome: 'MATCH', reasons: [] }, variants: [] }],
    }));
    const view = renderShell(runtimeWith(async () => discovery(), undefined, undefined, { filterOptions: options, searchCourses: search }));
    await screen.findByRole('heading', { name: 'Filters' });
    expect(view.container.querySelector('.bcsp-state-panel__detail')?.textContent).toMatch(/apply/iu);
    fireEvent.click(screen.getByRole('checkbox', { name: /NB/u }));
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await waitFor(() => expect(options).toHaveBeenCalledTimes(6));
    expect(view.container.querySelector('.bcsp-state-panel__detail')?.textContent).toBe(lookupMessage('en-US', 'search.start_body'));
    options.mockClear();
    fireEvent.click(view.container.querySelector('.bcsp-search-workspace__submit button')!);
    await screen.findByRole('heading', { name: 'Course results' });
    const jump = screen.getByRole('spinbutton', { name: 'Go to page' });
    for (const value of ['0', '179', '1.5']) {
      fireEvent.change(jump, { target: { value } });
      fireEvent.keyDown(jump, { key: 'Enter' });
      expect(jump.getAttribute('aria-invalid')).toBe('true');
      expect(document.getElementById(jump.getAttribute('aria-describedby')!)?.textContent).toContain('178');
      expect(search).toHaveBeenCalledTimes(1);
    }
    fireEvent.change(jump, { target: { value: '178' } });
    fireEvent.keyDown(jump, { key: 'Enter' });
    await waitFor(() => expect(document.activeElement).toBe(document.getElementById('bcsp-search-results-title')));
    expect(search.mock.calls[1]?.[0]).toEqual({ ...search.mock.calls[0]![0], page: { page: 178, pageSize: 25 } });
    const open = screen.getByRole('checkbox', { name: 'Open' });
    const banner = view.container.querySelector<HTMLElement>('.search-results__changed')!;
    fireEvent.click(open); expect(banner.dataset.visible).toBe('true');
    fireEvent.click(open); expect(banner.dataset.visible).toBe('false');
    fireEvent.click(open); fireEvent.click(within(banner).getByRole('button', { name: 'Search' }));
    await waitFor(() => expect(banner.dataset.visible).toBe('false'));
    expect(search).toHaveBeenCalledTimes(3);
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 220)); });
    expect(options).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('checkbox', { name: /NK/u }));
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await waitFor(() => expect(options).toHaveBeenCalledTimes(6));
    expect(options.mock.calls.every(([request]) => request.campuses.includes('NK'))).toBe(true);
  });

  it('retries a shrinking page once, retaining controls and focus on the last valid page', async () => {
    const item = { group: { key: { term: TERM, campus: 'NB', courseString: '01:198:111' }, variantKeys: [] },
      explanation: { outcome: 'MATCH' as const, reasons: [] }, variants: [] };
    const search = vi.fn<ProductApiPort['searchCourses']>(async (request) => ({
      contractVersion: 3, items: request.page.page === 8 ? [] : [item],
      page: { ...request.page, total: request.page.page === 1 ? 200 : 52, totalPages: request.page.page === 1 ? 8 : 3 },
    }));
    renderShell(runtimeWith(async () => discovery(), undefined, undefined, { searchCourses: search }));
    fireEvent.click(await screen.findByRole('checkbox', { name: /NB/u }));
    fireEvent.click(screen.getByRole('button', { name: 'Apply' })); fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    const jump = await screen.findByRole('spinbutton', { name: 'Go to page' });
    fireEvent.change(jump, { target: { value: '8' } }); fireEvent.keyDown(jump, { key: 'Enter' });
    await waitFor(() => expect((jump as HTMLInputElement).value).toBe('3'));
    expect(search.mock.calls.map(([request]) => request.page.page)).toEqual([1, 8, 3]);
    expect(search.mock.calls[2]![0].filters).toEqual(search.mock.calls[0]![0].filters);
    expect(document.activeElement).toBe(document.getElementById('bcsp-search-results-title'));
    expect(screen.queryByRole('heading', { name: 'No matching records' })).toBeNull();
  });

  it('compares inactive auxiliary flags without modifying the draft', async () => {
    const search = vi.fn<ProductApiPort['searchCourses']>().mockResolvedValue({ contractVersion: 3,
      items: [{ group: { key: { term: TERM, campus: 'NB', courseString: 'A' }, variantKeys: [] },
        explanation: { outcome: 'MATCH', reasons: [] }, variants: [] }], page: { page: 1, pageSize: 25, total: 1, totalPages: 1 } });
    const view = renderShell(runtimeWith(async () => hydratedDiscovery(), undefined, undefined, { searchCourses: search }));
    fireEvent.click(await screen.findByRole('checkbox', { name: /NB/u })); fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    fireEvent.click(screen.getByRole('button', { name: 'Search' })); await screen.findByRole('heading', { name: 'Course results' });
    const toggle = view.container.querySelector<HTMLInputElement>('[data-filter-row="FLT-S04a"] .filter-panel__incomplete input')!;
    const banner = view.container.querySelector<HTMLElement>('.search-results__changed')!;
    fireEvent.click(toggle); expect(toggle.checked).toBe(true); expect(banner.dataset.visible).toBe('false');
    const coreMode = screen.getByRole('combobox', { name: 'Core code match mode' }) as HTMLSelectElement;
    expect(coreMode.disabled).toBe(false);
    fireEvent.change(coreMode, { target: { value: 'ALL' } });
    expect(coreMode.value).toBe('ALL');
    const timingFlag = view.container.querySelector<HTMLInputElement>('[data-filter-row="FLT-S04b"] .filter-panel__incomplete input')!;
    fireEvent.click(timingFlag);
    expect(timingFlag.checked).toBe(true);
    expect(banner.dataset.visible).toBe('false');
    const timing = screen.getByRole('checkbox', { name: 'Synchronous' });
    fireEvent.click(timing);
    expect(banner.dataset.visible).toBe('true');
    fireEvent.click(timing);
    expect(banner.dataset.visible).toBe('false');
    const modality = screen.getByRole('checkbox', { name: 'In person' });
    fireEvent.click(modality); expect(banner.dataset.visible).toBe('true');
    fireEvent.click(modality); expect(banner.dataset.visible).toBe('false'); expect(toggle.checked).toBe(true);
  });

  it.each([
    ['unrequested', 'Not loaded 0/3'], ['partial', 'Partially available 1/3'],
    ['scheduled', 'Retry scheduled'], ['terminal', 'Load failed; retry available'],
    ['problem', 'Load failed; retry available'], ['no targets', 'No targets reported 0/0'],
    ['retry timestamp', 'Retry scheduled'], ['issue retry', 'Retry scheduled'],
  ] as const)('shows the same %s term state in the rail and headline', async (kind, label) => {
    const base = serviceStatus('PARTIALLY_READY', 'CURRENT', kind === 'no targets' ? 0 : 3);
    const scheduled = kind === 'scheduled' || kind === 'retry timestamp' || kind === 'issue retry';
    const state: ServiceStatusV2 = { ...base,
      automaticTermSummaries: automaticTermSummaries(kind === 'partial' ? 1 : 0, base.targets.length),
      targets: base.targets.map((target, i) => ({ ...target, usable: kind === 'partial' && i === 0,
        snapshotAvailability: kind === 'unrequested' ? 'UNREQUESTED' : 'NO_COMPLETE_SNAPSHOT',
        workState: kind === 'scheduled' || kind === 'terminal' ? 'RETRY_WAIT' : 'IDLE',
        nextRetryAt: kind === 'scheduled' || kind === 'retry timestamp' ? OBSERVED_AT : null,
        error: kind === 'terminal' ? { code: 'FAILED', httpStatus: 503, contentType: null, contentEncoding: null,
          decodedBytes: null, errorClass: null, errorChain: null, traceId: null } : null })),
      issues: kind === 'problem' || kind === 'issue retry' ? [{ code: 'BLOCKED', target: { term: TERM, campus: 'NB' }, component: 'CATALOG',
        severity: 'DEGRADED', recovery: scheduled ? 'AUTOMATIC_RETRY' : 'USER_ACTION_REQUIRED', retryAt: scheduled ? OBSERVED_AT : null }] : [],
    };
    const view = renderShell(runtimeWith(async () => discovery(), undefined, async () => state));
    await screen.findByRole('heading', { name: 'Filters' });
    for (const selector of ['.bcsp-service-status__headline', '[data-scope-cell="term-0"]']) {
      const text = view.container.querySelector(selector)?.textContent;
      expect(text).toContain(label);
      if (kind !== 'unrequested') expect(text).not.toContain('Not loaded');
      if (!scheduled) expect(text).not.toContain('Retry scheduled');
    }
    expect(view.container.querySelector('.bcsp-service-status')?.hasAttribute('data-expanded')).toBe(scheduled);
  });

  it('publishes level changes without re-announcing activity or remounting shared stylesheet resources', async () => {
    let snapshot = serviceStatus();
    const view = renderShell(runtimeWith(async () => discovery(), undefined, async () => snapshot));
    await screen.findByRole('heading', { name: 'Filters' });
    const live = view.container.querySelector<HTMLElement>('.bcsp-service-status [role="status"]')!;
    const changes = vi.fn();
    const observer = new MutationObserver(changes);
    observer.observe(live, { subtree: true, childList: true, characterData: true });
    try {
      snapshot = { ...snapshot, operations: [{ target: { campus: 'NB', term: TERM }, startedAt: OBSERVED_AT, stage: 'SNAPSHOT_PUBLISH' }] };
      await act(async () => { window.dispatchEvent(new Event('online')); });
      expect(changes).not.toHaveBeenCalled();
      snapshot = serviceStatus('DEGRADED', 'STALE');
      await act(async () => { window.dispatchEvent(new Event('online')); });
      expect(changes).toHaveBeenCalledTimes(1);
    } finally { observer.disconnect(); }
    fireEvent.click(screen.getByRole('link', { name: /Watch desk/u }));
    fireEvent.click(screen.getByRole('link', { name: /Courses/u }));
    for (const marker of ['design-system', 'shell-styles', 'search-workspace-styles', 'watch-workspace']) {
      expect(document.querySelectorAll('style[data-bcsp-' + marker + ']')).toHaveLength(1);
    }
  });

  it('deduplicates stylesheet resources shared by overlapping mounts', () => {
    const one = render(<><DesignSystemStyles /><ShellStyles /></>);
    const two = render(<><DesignSystemStyles /><ShellStyles /></>);
    for (const attribute of ['data-bcsp-design-system', 'data-bcsp-shell-styles']) {
      expect(document.querySelectorAll('style[' + attribute + ']')).toHaveLength(1);
    }
    one.unmount();
    expect(document.querySelector('style[data-bcsp-shell-styles]')?.textContent).toBe(BCSP_SHELL_CSS);
    two.unmount();
  });

  it('uses the same dark palette and metadata for both products', () => {
    const expected = {
      'paper': '#1e1e1e',
      'paper-raised': '#252526',
      'surface-2': '#2d2d2d',
      'field': '#313131',
      'surface-3': '#383838',
      'surface-selected': '#20333f',
      'accent-tint': '#20333f',
      'info-tint': '#20333f',
      'accent-tint-strong': '#1c3e55',
      'ink': '#d4d4d4',
      'ink-2': '#b7b7b7',
      'ink-muted': '#9b9b9b',
      'ink-faint': '#9b9b9b',
      'muted-ink': '#9b9b9b',
      'ink-disabled': '#6b6b6b',
      'line': '#3b3b3b',
      'line-soft': '#343434',
      'line-control': '#454545',
      'line-strong': '#7a7a7a',
      'accent': '#0e639c',
      'accent-hover': '#1475b2',
      'accent-active': '#0c5485',
      'accent-line': '#2072a7',
      'accent-ink': '#ffffff',
      'accent-text': '#4daafc',
      'info': '#4daafc',
      'focus': '#007fd4',
      'ok': '#73c991',
      'ok-mark': '#2ea043',
      'ok-tint': '#253c2a',
      'ok-line': '#305d39',
      'warn': '#cca700',
      'warn-tint': '#403a20',
      'warn-line': '#756623',
      'danger': '#efb1a8',
      'danger-mark': '#f14c4c',
      'danger-fill': '#c24040',
      'danger-fill-hover': '#ab3838',
      'danger-fill-active': '#9b3333',
      'danger-tint': '#4d2424',
      'danger-line': '#865050',
      'info-line': '#3a5a6b',
      hover: 'rgba(255, 255, 255, 0.047)',
      'hover-soft': 'rgba(255, 255, 255, 0.02)',
      scrim: 'rgba(0, 0, 0, 0.6)',
    };
    for (const [name, value] of Object.entries(expected)) expect(token(name), name).toBe(value);
    expect(paletteBlock).toContain('color-scheme: dark;');
    expect(rootTokens.has('ink-inverse')).toBe(false);
    expect(rootTokens.has('surface-inverse')).toBe(false);
    for (const target of ['local', 'public']) {
      const html = readFileSync(resolve(process.cwd(), target + '.html'), 'utf8');
      const entry = new DOMParser().parseFromString(html, 'text/html');
      expect(entry.documentElement.getAttributeNames()).toEqual(['lang']);
      expect(entry.documentElement.lang).toBe('en-US');
      expect(entry.body.getAttribute('style')).toBe('margin:0;background:#1e1e1e;color:#d4d4d4');
      expect(entry.querySelector('meta[name="color-scheme"]')?.getAttribute('content')).toBe('dark');
      expect(entry.querySelectorAll('meta[name="theme-color"]')).toHaveLength(1);
      expect(entry.querySelector('meta[name="theme-color"]')?.getAttribute('content')).toBe(token('paper'));
    }
  });

  it('checks the WCAG contrast of every active proposal pair against the shipped tokens', () => {
    // In proposal order. Pair 58 belonged to the retired inverse synchronization surface.
    // The three disabled-control pairs (59 through 61) have no minimum contrast.
    const groups: readonly [string, number | null, string[]][] = [
      ['ink', 4.5, ['paper', 'paper-raised', 'surface-2', 'field', 'surface-3', 'surface-selected',
        'accent-tint-strong', 'ok-tint', 'warn-tint', 'danger-tint', 'hover/paper-raised', 'hover/paper', 'hover/surface-2']],
      ['ink-2', 4.5, ['paper', 'paper-raised', 'surface-2', 'surface-3', 'surface-selected',
        'accent-tint-strong', 'ok-tint', 'warn-tint', 'danger-tint', 'hover-soft/paper-raised', 'hover/paper-raised']],
      ['ink-muted', 4.5, ['paper', 'paper-raised', 'surface-2', 'field', 'surface-selected', 'hover/paper-raised', 'hover-soft/paper-raised']],
      ['accent-ink', 4.5, ['accent', 'accent-hover', 'accent-active', 'danger-fill', 'danger-fill-hover', 'danger-fill-active']],
      ['accent-text', 4.5, ['paper', 'paper-raised', 'accent-tint', 'hover/paper-raised']],
      ['ok', 4.5, ['paper-raised', 'surface-2', 'ok-tint', 'hover/paper-raised', 'surface-selected']],
      ['warn', 4.5, ['paper-raised', 'surface-2', 'warn-tint', 'hover/paper-raised', 'surface-selected']],
      ['warn', 3, ['paper']],
      ['danger', 4.5, ['paper-raised', 'surface-2', 'danger-tint', 'hover/paper-raised']],
      ['danger', 3, ['field']],
      ['ink-disabled', null, ['paper-raised', 'paper', 'surface-2']],
      ['focus', 3, ['paper', 'paper-raised', 'surface-2', 'field', 'surface-selected', 'hover/paper-raised', 'danger-tint']],
      ['accent-text', 3, ['ok-tint', 'warn-tint', 'accent-tint-strong']],
      ['info', 3, ['line']],
      ['line-strong', 3, ['paper-raised', 'field', 'paper', 'surface-2', 'hover/paper-raised']],
      ['ok-mark', 3, ['paper-raised', 'surface-2', 'ok-tint', 'hover/paper-raised', 'surface-selected', 'line']],
      ['danger-mark', 3, ['paper-raised', 'surface-2', 'danger-tint', 'hover/paper-raised', 'surface-selected', 'line']],
    ];
    expect(groups.reduce((count, [, , surfaces]) => count + surfaces.length, 0)).toBe(88);
    for (const [foreground, minimum, surfaces] of groups) {
      for (const surface of surfaces) {
        const ratio = contrast(foreground, surface);
        expect(Number.isFinite(ratio)).toBe(true);
        if (minimum !== null) expect(ratio, foreground + ' on ' + surface).toBeGreaterThanOrEqual(minimum);
      }
    }
    // Pair 12 also covers the soft hover on a raised surface.
    expect(contrast('ink', 'hover-soft/paper-raised')).toBeGreaterThanOrEqual(4.5);
  });

  it('keeps palette literals, radii, elevation and typography scoped across all product styles', () => {
    const sheets = globSync('src/ui/**/*.{ts,tsx}').flatMap((path) => {
      const source = readFileSync(path, 'utf8');
      return [...source.matchAll(/\b\w+_CSS = String\.raw`([\s\S]*?)`/gu)].map((match) => match[1]!);
    });
    expect(sheets.length).toBeGreaterThanOrEqual(10);
    const css = sheets.join('\n').replace(/\/\*[\s\S]*?\*\//gu, '');
    expect(css.match(/:root\s*\{/gu)).toHaveLength(1);
    expect(css.replace(/:root\s*\{[^{}]*\}/u, '')).not.toMatch(/#[\da-f]{3,8}\b|\b(?:rgb|hsl)a?\(/iu);
    expect(css).not.toMatch(/prefers-color-scheme|data-bcsp-theme|linear-gradient|letter-spacing:|text-transform:|font-style:\s*italic/u);
    const elevated = [];
    for (const [, selector, declarations] of css.matchAll(/([^{}]+)\{([^{}]*)\}/gu)) {
      for (const radius of declarations!.matchAll(/border(?:-[\w-]+)?-radius:\s*([^;]+);/gu)) {
        expect(radius[1]!.trim().split(/\s+/u).every((part) => /^(?:0|var\(--bcsp-radius-(?:[123]|pill)\))$/u.test(part)), selector).toBe(true);
      }
      if (declarations!.includes('box-shadow:')) {
        expect(declarations).toContain('box-shadow: var(--bcsp-elev-2);');
        elevated.push(selector!.trim());
      }
      if (/font-family:\s*var\(--bcsp-font-(?:mono|data)\)/u.test(declarations!)) {
        expect(declarations, selector).toContain('font-variant-ligatures: none;');
      }
    }
    expect(elevated.sort()).toEqual([
      '.bcsp-skip-link', '.filter-panel__dictionary-input + .filter-panel__dictionary-options',
      '.local-personal-sync', '.watch-toast',
    ]);
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('@media (prefers-reduced-motion: reduce)');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain(':focus-visible');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('.bcsp-action--danger');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('.bcsp-action--danger-outline');
    expect(BCSP_SHELL_CSS).toMatch(/\.bcsp-navigation\s*\{[\s\S]*?position:\s*sticky;/u);
    expect(BCSP_SHELL_CSS).toMatch(/\.bcsp-navigation\s*\{[\s\S]*?top:\s*0;/u);
    expect(BCSP_SHELL_CSS).toContain('scroll-margin-top: var(--bcsp-navigation-height');
  });

  it('puts a [hidden] { display: none !important } rule in the shared token layer', () => {
    // Module classes such as .bcsp-search-workspace set display: grid, which beats the
    // user-agent [hidden] rule; the shared layer restores it with !important. This checks
    // the rule text only: jsdom does not compute the cascade, so the computed display is a
    // browser check.
    expect(BCSP_DESIGN_SYSTEM_CSS).toMatch(/(?:^|\n)\[hidden\]\s*\{\s*display:\s*none\s*!important;\s*\}/u);
  });

  it('lets the Section identity line wrap instead of widening the detail header', () => {
    // A term or campus segment of a local address can be one 64-character word.
    const routeMeta = /\.bcsp-search-workspace__route-meta\s*\{([^}]*)\}/u.exec(SEARCH_WORKSPACE_CSS)?.[1] ?? '';
    expect(routeMeta).toMatch(/(?:^|;)\s*min-width:\s*0;/u);
    expect(routeMeta).toMatch(/overflow-wrap:\s*anywhere;/u);
  });

  it('renders the destructive ActionButton tones as the design-system danger classes', () => {
    // Spec section 7 #16: the tone prop is the only way a destructive control
    // reaches the danger styling, so assert the rendered class, not the CSS text.
    const { unmount } = render(<ActionButton tone="danger">Confirm delete</ActionButton>);
    const danger = screen.getByRole('button', { name: 'Confirm delete' });
    expect(danger.classList.contains('bcsp-action')).toBe(true);
    expect(danger.classList.contains('bcsp-action--danger')).toBe(true);
    expect(danger.classList.contains('bcsp-action--danger-outline')).toBe(false);
    unmount();

    render(<ActionButton tone="danger-outline">Stop</ActionButton>);
    const outline = screen.getByRole('button', { name: 'Stop' });
    expect(outline.classList.contains('bcsp-action--danger-outline')).toBe(true);
    expect(outline.classList.contains('bcsp-action--danger')).toBe(false);
  });

  it('places healthy and preparing status in two rows with diagnostics beside the counts', () => {
    expect(BCSP_SHELL_CSS).toContain('grid-template-areas: "headline operation operation progress" "counts counts diagnostics diagnostics"');
    for (const [part, area] of Object.entries({
      lead: 'headline', operation: 'operation', progress: 'progress', counts: 'counts',
    })) {
      expect(BCSP_SHELL_CSS).toContain('.bcsp-service-status:not([data-expanded]) .bcsp-service-status__' + part + ' { grid-area: ' + area + '; }');
    }
    expect(BCSP_SHELL_CSS).toMatch(/\.bcsp-service-status__detail > summary\s*\{[^}]*grid-column:\s*3 \/ -1/u);
    expect(BCSP_SHELL_CSS).toMatch(/\.bcsp-workspace__heading\s*\{[^}]*padding-bottom:\s*var\(--bcsp-space-2\)/u);
  });

  it('keeps current product transitions explicit and reduced-motion aware', () => {
    const productCss = [
      BCSP_DESIGN_SYSTEM_CSS,
      BCSP_SHELL_CSS,
      FILTER_PANEL_CSS,
      SEARCH_RESULTS_CSS,
      WATCH_WORKSPACE_CSS,
    ].join('\n');
    expect(productCss).not.toMatch(/transition:\s*all\b/u);
    expect(productCss).not.toMatch(/\bease-in(?!-out)\b/u);
    expect(FILTER_PANEL_CSS).not.toContain('transition:');
    expect(BCSP_SHELL_CSS).toContain('@media (prefers-reduced-motion: reduce)');
    expect(SEARCH_RESULTS_CSS).toContain('@media (prefers-reduced-motion: reduce)');
    expect(WATCH_WORKSPACE_CSS).toContain('@media (prefers-reduced-motion: reduce)');
  });
});

it('places selected chips on their own row and preserves a usable height for a desktop rail below diagnostics', () => {
  expect(FILTER_PANEL_CSS).toMatch(/\.filter-panel__chips\s*\{\s*grid-column: 1 \/ -1;\s*grid-row: 2;/u);
  expect(FILTER_PANEL_CSS).toMatch(/\.filter-panel__empty\s*\{\s*grid-column: 2 \/ -1;\s*grid-row: 1;/u);
  expect(SEARCH_WORKSPACE_CSS).toMatch(/max-height: max\(16rem, calc\(100dvh[^;]*--bcsp-rail-offset/u);
  expect(WATCH_WORKSPACE_CSS).toMatch(/\.watch-toast__links a, a\.watch-workspace__index\s*\{[^}]*min-height: var\(--bcsp-control-h-sm\)/u);
});
