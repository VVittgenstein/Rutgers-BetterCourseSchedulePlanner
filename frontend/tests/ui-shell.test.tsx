// @vitest-environment jsdom

import axe from 'axe-core';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { PublicCompositionRoot } from '../src/ui/public/PublicCompositionRoot';
import { BCSP_SHELL_CSS } from '../src/ui/shared/application';
import { ActionButton, BCSP_DESIGN_SYSTEM_CSS } from '../src/ui/shared/design-system';
import { SEARCH_WORKSPACE_CSS } from '../src/ui/shared/search';
import { FILTER_PANEL_CSS } from '../src/ui/shared/search/filters/FilterPanel';
import { SEARCH_RESULTS_CSS } from '../src/ui/shared/search/results';
import { WATCH_WORKSPACE_CSS } from '../src/ui/shared/watch';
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

const filterSchema = JSON.parse(readFileSync(
  resolve(process.cwd(), '../crates/bcsp-contracts/tests/golden/filter-schema-v1.json'),
  'utf8',
)) as FilterSchemaV1;

function known(value: string) {
  return { knowledge: 'KNOWN', presence: { presence: 'PRESENT', value } } as const;
}

function luminance(hex: string): number {
  const channels = hex.match(/[0-9a-f]{2}/giu)?.map((value) => Number.parseInt(value, 16) / 255);
  if (channels?.length !== 3) throw new Error(`invalid color ${hex}`);
  const linear = channels.map((value) => value <= 0.04045
    ? value / 12.92
    : ((value + 0.055) / 1.055) ** 2.4);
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
      ],
    },
    automaticTermSummaries: [
      { term: TERM, readyTargetCount, totalTargetCount: targetCount },
      { term: NEXT_TERM, readyTargetCount: 0, totalTargetCount: 0 },
    ],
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
      searchSections: uncalled,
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
    expect(screen.getByText('Preparing course data')).toBeTruthy();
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
    expect(screen.getByText('All course data is ready')).toBeTruthy();
    expect(screen.getAllByText('2/2')).toHaveLength(1);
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
      automaticTermSummaries: [
        { term: TERM, readyTargetCount: 1, totalTargetCount: 2 },
        { term: NEXT_TERM, readyTargetCount: 0, totalTargetCount: 0 },
      ],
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
      /1 Campus target is available|1 Campus targets are available/u,
      { selector: '.bcsp-service-status__headline' },
    )).toBeTruthy();
    expect(screen.queryByText('All course data is ready')).toBeNull();
    expect(screen.queryByText('Loading is incomplete; retrying')).toBeNull();
    expect(screen.getByText('1/2')).toBeTruthy();
  });

  it('expands a retained ready snapshot when the service connection is interrupted', async () => {
    const statusRequest = vi.fn<ProductApiPort['serviceStatus']>()
      .mockResolvedValueOnce(serviceStatus())
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValue(serviceStatus());
    renderShell(runtimeWith(async () => discovery(), undefined, statusRequest));

    expect(await screen.findByText('All course data is ready')).toBeTruthy();
    globalThis.dispatchEvent(new Event('online'));

    expect(await screen.findByText(
      'Service connection interrupted',
      { selector: '.bcsp-service-status__headline' },
    )).toBeTruthy();
    expect(screen.getByText(
      'Service connection interrupted',
      { selector: '.bcsp-service-status__diagnostics p' },
    )).toBeTruthy();
    expect(screen.queryByText('All course data is ready')).toBeNull();
    const retry = screen.getByRole('button', { name: 'Retry' });
    // Recovery sits in the card's first row, not inside the collapsed diagnostics.
    expect(retry.closest('details:not([open])')).toBeNull();
    expect(retry.closest('.bcsp-service-status__lead')).not.toBeNull();
    // The headline describes it, which tells it apart from a page panel's Retry.
    expect(screen.getByRole('button', { name: 'Retry', description: 'Service connection interrupted' }))
      .toBe(retry);

    const card = document.getElementById('bcsp-system-status');
    if (card === null) throw new Error('Expected the status card.');
    const requestsBeforeRetry = statusRequest.mock.calls.length;
    retry.focus();
    fireEvent.click(retry);
    // Retry leaves with the interruption; keyboard focus stays in the card, not on <body>.
    expect(document.activeElement).toBe(card);
    // Reconnecting shows the retained snapshot at once; only `connected` proves the
    // retried request succeeded.
    await waitFor(() => expect(card.getAttribute('data-connection')).toBe('connected'));
    expect(await screen.findByText('All course data is ready')).toBeTruthy();
    expect(statusRequest.mock.calls.length).toBeGreaterThan(requestsBeforeRetry);
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
    expect(document.activeElement).toBe(card);
  });

  it('returns the card to interrupted with Retry when the retried status request fails again', async () => {
    const statusRequest = vi.fn<ProductApiPort['serviceStatus']>()
      .mockResolvedValueOnce(serviceStatus())
      .mockRejectedValue(new Error('offline'));
    renderShell(runtimeWith(async () => discovery(), undefined, statusRequest));

    expect(await screen.findByText('All course data is ready')).toBeTruthy();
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
    expect(await screen.findByText('2/2')).toBeTruthy();
    expect(screen.getAllByText(/Course data remains available; a refresh failed and will retry/u).length)
      .toBeGreaterThan(0);
    expect(screen.queryByText('All course data is ready')).toBeNull();
    expect(screen.getAllByText(/Refresh failed; retry scheduled/u).length).toBeGreaterThan(0);
    stale.unmount();

    const empty = renderShell(runtimeWith(
      async () => discovery('CURRENT', 0),
      undefined,
      async () => serviceStatus('INITIALIZING', 'UNAVAILABLE', 0),
    ));
    expect(await screen.findByRole('heading', { name: 'Search courses' })).toBeTruthy();
    expect(screen.getAllByRole('radio', { name: /Summer 2026|Fall 2026/u })).toHaveLength(2);
    expect(document.querySelector('.query-scope')?.textContent).toContain('Not loaded 0/3');
    expect(screen.getByRole('button', { name: 'Apply' }).hasAttribute('disabled')).toBe(true);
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

      expect(await screen.findByText('Summer 2026 · NB · 12345')).toBeTruthy();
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

    await screen.findByText('All course data is ready');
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

  it('keeps the chosen ink, paper, accent, focus, and reduced-motion rules in the shared token layer', () => {
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('--bcsp-paper: #F6F6F4');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('--bcsp-ink: #1A1A1A');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('--bcsp-accent: #CC0033');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain(':focus-visible');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('@media (prefers-reduced-motion: reduce)');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('@media (prefers-color-scheme: dark)');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('color-scheme: dark');
    const radii = [...BCSP_DESIGN_SYSTEM_CSS.matchAll(/border-radius:\s*([^;]+);/gu)]
      .map((match) => match[1]?.trim());
    expect(radii.length).toBeGreaterThan(0);
    for (const radius of radii) {
      expect(
        ['0', 'var(--bcsp-radius-1)', 'var(--bcsp-radius-2)', 'var(--bcsp-radius-3)', 'var(--bcsp-radius-pill)'],
        radius,
      ).toContain(radius);
    }
    expect(BCSP_DESIGN_SYSTEM_CSS).not.toMatch(/linear-gradient|box-shadow/u);
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('.bcsp-action--danger');
    expect(BCSP_DESIGN_SYSTEM_CSS).toContain('.bcsp-action--danger-outline');
    expect(contrast('1A1A1A', 'F6F6F4')).toBeGreaterThan(7);
    expect(contrast('5C5C58', 'F6F6F4')).toBeGreaterThan(4.5);
    expect(contrast('FFFFFF', 'CC0033')).toBeGreaterThan(4.5);
    expect(contrast('ECECEA', '1B1C1F')).toBeGreaterThan(7);
    expect(contrast('A8A8A5', '1B1C1F')).toBeGreaterThan(4.5);
    expect(contrast('FFFFFF', 'E5153F')).toBeGreaterThan(4.5);
    expect(contrast('FF5C7A', '1B1C1F')).toBeGreaterThan(4.5);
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

  it('folds the settled status card into two rows so the heading leaves no empty band', () => {
    // The card is the tall half of the heading grid. While nothing is loading,
    // retrying or degraded it lays its five DOM rows out as headline + two rows,
    // and it only stacks back out under [data-expanded], where the height is earned.
    expect(BCSP_SHELL_CSS).toMatch(
      /\.bcsp-service-status:not\(\[data-expanded\]\)\s*\{[^}]*grid-template-columns:\s*minmax\(0, 1fr\) auto/u,
    );
    for (const part of ['lead', 'operation', 'progress', 'counts', 'detail']) {
      expect(BCSP_SHELL_CSS).toMatch(
        new RegExp(
          `\\.bcsp-service-status:not\\(\\[data-expanded\\]\\) \\.bcsp-service-status__${part}\\s*\\{[^}]*grid-area:`,
          'u',
        ),
      );
    }
    expect(BCSP_SHELL_CSS).toMatch(
      /\.bcsp-workspace__heading\s*\{[^}]*padding-bottom:\s*var\(--bcsp-space-2\)/u,
    );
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
