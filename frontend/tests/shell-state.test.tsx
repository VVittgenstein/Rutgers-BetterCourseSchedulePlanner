// @vitest-environment jsdom

import { readFileSync } from 'node:fs';
import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import type {
  CatalogDiscoveryAvailability,
  CatalogDiscoveryResponseV1,
  FilterFieldSchemaV1,
  FilterSchemaV1,
  ProductApiPort,
  ProductRuntimePort,
  ServiceStatusV2,
} from '../src/ui/shared/product';
import { useShellDataState } from '../src/ui/shared/shell';

const OBSERVED_AT = '2026-07-15T00:00:00Z';

const TERM_FIELD = {
  stableId: 'FLT-C01',
  requestField: 'term',
  scope: 'COURSE',
  valueKind: 'TERM_ID',
  neutral: 'REQUIRED',
  default: 'REQUIRED',
  canonicalNeutral: { kind: 'REQUIRED' },
  normalization: ['CANONICAL_IDENTITY'],
  validation: ['REQUIRED'],
  queryEncoding: 'EXACT_ONE',
  i18nKey: 'filters.term',
  chipOrder: 1,
} satisfies FilterFieldSchemaV1;

const FILTER_SCHEMA = {
  contractVersion: 1,
  fields: [
    TERM_FIELD,
    {
      ...TERM_FIELD,
      stableId: 'FLT-C02',
      requestField: 'campuses',
      valueKind: 'CAMPUS_CODE_SET',
      i18nKey: 'filters.campuses',
      chipOrder: 2,
    },
  ],
} satisfies FilterSchemaV1;

interface Deferred<T> {
  readonly promise: Promise<T>;
  resolve(value: T): void;
  reject(error: unknown): void;
}

function deferred<T>(): Deferred<T> {
  let resolvePromise!: (value: T) => void;
  let rejectPromise!: (error: unknown) => void;
  const promise = new Promise<T>((resolve, reject) => {
    resolvePromise = resolve;
    rejectPromise = reject;
  });
  return { promise, reject: rejectPromise, resolve: resolvePromise };
}

function discovery(
  availability: CatalogDiscoveryAvailability,
  targetCount = 1,
  observationId = 'synthetic-observation',
): CatalogDiscoveryResponseV1 {
  const point = {
    observationId,
    observedAt: OBSERVED_AT,
    contentVersion: 1,
  };
  const provenance = {
    observationId,
    sourceId: 'synthetic-selector',
    sourceKind: 'SELECTOR' as const,
    observedAt: OBSERVED_AT,
    payloadDigest: 'synthetic-digest',
  };
  return {
    contractVersion: 1,
    observedAt: OBSERVED_AT,
    status: {
      availability,
      latestAttempt: point,
      lastSuccess: availability === 'UNAVAILABLE_NO_FIRST_SUCCESS' ? null : point,
      isStale: availability !== 'CURRENT',
      error: availability === 'CURRENT' ? null : { class: 'TRANSPORT', code: 'SYNTHETIC' },
    },
    sources: [],
    coreCodeDictionaries: [],
    targets: Array.from({ length: targetCount }, (_, index) => ({
      key: { term: `SYNTHETIC-${index}`, campus: 'TEST' },
      termLabel: { knowledge: 'KNOWN', presence: { presence: 'PRESENT', value: 'Synthetic term' } },
      campusLabel: { knowledge: 'KNOWN', presence: { presence: 'PRESENT', value: 'Test campus' } },
      provenance,
    })),
    subjects: [],
  };
}

function catalogHydratedDiscovery(
  response: CatalogDiscoveryResponseV1,
): CatalogDiscoveryResponseV1 {
  const target = response.targets[0]?.key;
  if (target === undefined) throw new Error('hydrated discovery requires a target');
  return {
    ...response,
    subjects: [{
      code: '198',
      label: {
        knowledge: 'KNOWN',
        presence: { presence: 'PRESENT', value: 'Computer Science' },
      },
      provenance: {
        kind: 'CATALOG',
        contentVersion: 1,
        catalog: {
          observationId: '30000000-0000-4000-8000-000000000001',
          source: 'RUTGERS_CATALOG',
          target,
          observedAt: OBSERVED_AT,
          payloadDigest: 'b'.repeat(64),
        },
      },
      target,
    }],
  };
}

function unused(): never {
  throw new Error('unexpected ProductApiPort call');
}

function runtimeWith(product: Pick<ProductApiPort, 'filterSchema' | 'catalogDiscovery'>) {
  const api: ProductApiPort = {
    ...product,
    filterOptions: unused,
    validateDynamicFilters: unused,
    courseDetail: unused,
    openSectionStatus: unused,
    openStatus: unused,
    serviceStatus: unused,
    searchCourses: unused,

    sectionDetail: unused,
  };
  return {
    product: api,
    watch: {
      state: 'IDLE',
      lastContactAt: null,
      recovery: { phase: 'IDLE', attempt: 0, nextAttemptAt: null },
      subscribeRecovery: () => () => undefined,
      subscribeContact: () => () => undefined,
      connect: unused,
      disconnect: unused,
      send: unused,
      subscribe: () => () => undefined,
      subscribeState: () => () => undefined,
    },
    dispose: unused,
  } satisfies ProductRuntimePort;
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('shell data state', () => {
  it('loads schema and discovery concurrently and publishes the exact ready snapshot', async () => {
    const schemaRequest = deferred<FilterSchemaV1>();
    const discoveryRequest = deferred<CatalogDiscoveryResponseV1>();
    const signals: AbortSignal[] = [];
    const runtime = runtimeWith({
      filterSchema: vi.fn((_signal) => {
        if (_signal !== undefined) signals.push(_signal);
        return schemaRequest.promise;
      }),
      catalogDiscovery: vi.fn((request, signal) => {
        expect(request).toEqual({ contractVersion: 1 });
        if (signal !== undefined) signals.push(signal);
        return discoveryRequest.promise;
      }),
    });

    const { result } = renderHook(() => useShellDataState(runtime));
    expect(result.current.state).toEqual({ status: 'LOADING' });
    await waitFor(() => expect(signals).toHaveLength(2));
    expect(signals[0]).toBe(signals[1]);

    const response = discovery('CURRENT');
    await act(async () => {
      schemaRequest.resolve(FILTER_SCHEMA);
      discoveryRequest.resolve(response);
      await Promise.all([schemaRequest.promise, discoveryRequest.promise]);
    });

    expect(result.current.state).toMatchObject({
      status: 'READY',
      discoveryState: 'CURRENT',
      discovery: response,
      filterCount: 2,
      filterSchema: FILTER_SCHEMA,
    });
  });

  it('hydrates late Catalog dictionaries when the service revision changes without reloading schema', async () => {
    const schemaRequest = deferred<FilterSchemaV1>();
    const initialRequest = deferred<CatalogDiscoveryResponseV1>();
    const hydrationRequest = deferred<CatalogDiscoveryResponseV1>();
    const hydrationSignals: AbortSignal[] = [];
    let discoveryCall = 0;
    const filterSchema = vi.fn<ProductApiPort['filterSchema']>(() => schemaRequest.promise);
    const catalogDiscovery = vi.fn<ProductApiPort['catalogDiscovery']>((_request, signal) => {
      discoveryCall += 1;
      if (discoveryCall === 1) return initialRequest.promise;
      if (signal !== undefined) hydrationSignals.push(signal);
      return hydrationRequest.promise;
    });
    const runtime = runtimeWith({ catalogDiscovery, filterSchema });
    const initial = discovery('CURRENT');
    const hydrated = catalogHydratedDiscovery(initial);

    const { result, rerender } = renderHook(
      ({ revision }) => useShellDataState(runtime, revision),
      { initialProps: { revision: 'catalog-0' } },
    );
    await act(async () => {
      schemaRequest.resolve(FILTER_SCHEMA);
      initialRequest.resolve(initial);
      await Promise.all([schemaRequest.promise, initialRequest.promise]);
    });
    expect(result.current.state).toMatchObject({
      status: 'READY',
      discovery: initial,
      filterSchema: FILTER_SCHEMA,
    });

    rerender({ revision: 'catalog-1' });
    await act(async () => { await Promise.resolve(); });
    expect(catalogDiscovery).toHaveBeenCalledTimes(2);
    expect(filterSchema).toHaveBeenCalledTimes(1);
    expect(result.current.state).toMatchObject({ status: 'READY', discovery: initial });

    await act(async () => {
      hydrationRequest.resolve(hydrated);
      await hydrationRequest.promise;
    });
    expect(result.current.state).toMatchObject({ status: 'READY', discovery: hydrated });
    expect(hydrationSignals).toHaveLength(1);

    rerender({ revision: 'catalog-1' });
    expect(catalogDiscovery).toHaveBeenCalledTimes(2);
    expect(filterSchema).toHaveBeenCalledTimes(1);
  });

  it('keeps the shell renderable through empty discovery revisions and hydrates without reloading schema', async () => {
    const initial = discovery('UNAVAILABLE_NO_FIRST_SUCCESS', 0, 'first-start-empty');
    const stillEmpty = discovery('CURRENT', 0, 'discovery-in-progress');
    const recovered = catalogHydratedDiscovery(discovery('CURRENT', 1, 'discovery-published'));
    const responses = [initial, stillEmpty, recovered];
    let discoveryCall = 0;
    const filterSchema = vi.fn<ProductApiPort['filterSchema']>(async () => FILTER_SCHEMA);
    const catalogDiscovery = vi.fn<ProductApiPort['catalogDiscovery']>(async () => {
      const response = responses[discoveryCall];
      discoveryCall += 1;
      if (response === undefined) throw new Error('unexpected discovery poll');
      return response;
    });
    const runtime = runtimeWith({ catalogDiscovery, filterSchema });

    const { result, rerender } = renderHook(
      ({ revision }) => useShellDataState(runtime, revision),
      { initialProps: { revision: 'starting' } },
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.state).toMatchObject({ status: 'READY', discovery: initial });

    rerender({ revision: 'discovered' });
    await act(async () => { await Promise.resolve(); });
    expect(result.current.state).toMatchObject({ status: 'READY', discovery: stillEmpty });
    expect(catalogDiscovery).toHaveBeenCalledTimes(2);

    rerender({ revision: 'published' });
    await act(async () => { await Promise.resolve(); });
    expect(result.current.state).toMatchObject({
      status: 'READY',
      discovery: recovered,
      filterSchema: FILTER_SCHEMA,
    });
    expect(catalogDiscovery).toHaveBeenCalledTimes(3);
    expect(filterSchema).toHaveBeenCalledTimes(1);

    rerender({ revision: 'published' });
    expect(catalogDiscovery).toHaveBeenCalledTimes(3);
  });

  it('cancels an in-flight service-driven discovery hydration when the shell unmounts', async () => {
    const hydrationRequest = deferred<CatalogDiscoveryResponseV1>();
    let hydrationSignal: AbortSignal | undefined;
    let discoveryCall = 0;
    const catalogDiscovery = vi.fn<ProductApiPort['catalogDiscovery']>((_request, signal) => {
      discoveryCall += 1;
      if (discoveryCall === 1) return Promise.resolve(discovery('CURRENT'));
      hydrationSignal = signal;
      return hydrationRequest.promise;
    });
    const runtime = runtimeWith({
      filterSchema: async () => FILTER_SCHEMA,
      catalogDiscovery,
    });

    const { result, rerender, unmount } = renderHook(
      ({ revision }) => useShellDataState(runtime, revision),
      { initialProps: { revision: 'catalog-0' } },
    );
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.state.status).toBe('READY');
    rerender({ revision: 'catalog-1' });
    await act(async () => { await Promise.resolve(); });
    expect(catalogDiscovery).toHaveBeenCalledTimes(2);
    expect(hydrationSignal?.aborted).toBe(false);

    act(() => unmount());
    expect(hydrationSignal?.aborted).toBe(true);
    expect(catalogDiscovery).toHaveBeenCalledTimes(2);
  });

  it.each([
    ['STALE_LAST_SUCCESS', 1, 'READY', 'STALE_LAST_SUCCESS'],
    ['UNAVAILABLE_NO_FIRST_SUCCESS', 1, 'READY', 'UNAVAILABLE'],
    ['CURRENT', 0, 'READY', 'CURRENT'],
  ] as const)(
    'classifies %s with %i targets as %s without hiding provenance',
    async (availability, targetCount, status, discoveryState) => {
      const response = discovery(availability, targetCount);
      const runtime = runtimeWith({
        filterSchema: async () => FILTER_SCHEMA,
        catalogDiscovery: async () => response,
      });

      const { result } = renderHook(() => useShellDataState(runtime));
      await waitFor(() => expect(result.current.state.status).toBe(status));
      expect(result.current.state).toMatchObject({
        discovery: response,
        discoveryState,
        filterCount: 2,
      });
    },
  );

  it('aborts failed and retried generations and ignores promises that settle late', async () => {
    const firstSchema = deferred<FilterSchemaV1>();
    const firstDiscovery = deferred<CatalogDiscoveryResponseV1>();
    const secondSchema = deferred<FilterSchemaV1>();
    const secondDiscovery = deferred<CatalogDiscoveryResponseV1>();
    const schemas = [firstSchema, secondSchema];
    const discoveries = [firstDiscovery, secondDiscovery];
    const signals: AbortSignal[] = [];
    let schemaCall = 0;
    let discoveryCall = 0;
    const runtime = runtimeWith({
      filterSchema: (_signal) => {
        if (_signal !== undefined) signals.push(_signal);
        const request = schemas[schemaCall];
        schemaCall += 1;
        if (request === undefined) throw new Error('unexpected schema retry');
        return request.promise;
      },
      catalogDiscovery: (_request, signal) => {
        if (signal !== undefined) signals.push(signal);
        const request = discoveries[discoveryCall];
        discoveryCall += 1;
        if (request === undefined) throw new Error('unexpected discovery retry');
        return request.promise;
      },
    });

    const { result } = renderHook(() => useShellDataState(runtime));
    await waitFor(() => expect(schemaCall).toBe(1));
    act(() => result.current.retry());
    await waitFor(() => expect(schemaCall).toBe(2));
    expect(signals[0]?.aborted).toBe(true);
    expect(signals[1]?.aborted).toBe(true);

    const current = discovery('CURRENT', 1, 'current-generation');
    await act(async () => {
      secondSchema.resolve(FILTER_SCHEMA);
      secondDiscovery.resolve(current);
      await Promise.all([secondSchema.promise, secondDiscovery.promise]);
    });
    expect(result.current.state).toMatchObject({
      status: 'READY',
      discovery: current,
    });

    const stale = discovery('STALE_LAST_SUCCESS', 1, 'aborted-generation');
    await act(async () => {
      firstSchema.resolve({ ...FILTER_SCHEMA, fields: [] });
      firstDiscovery.resolve(stale);
      await Promise.all([firstSchema.promise, firstDiscovery.promise]);
    });
    expect(result.current.state).toMatchObject({
      status: 'READY',
      discovery: current,
      filterCount: 2,
    });
  });

  it('exposes request failures as retryable errors', async () => {
    let attempt = 0;
    const runtime = runtimeWith({
      filterSchema: async () => FILTER_SCHEMA,
      catalogDiscovery: async () => {
        attempt += 1;
        if (attempt === 1) throw new Error('synthetic outage');
        return discovery('CURRENT');
      },
    });

    const { result } = renderHook(() => useShellDataState(runtime));
    await waitFor(() => expect(result.current.state).toEqual({
      status: 'ERROR',
      reason: 'SHELL_DATA_REQUEST_FAILED',
      message: 'synthetic outage',
    }));

    act(() => result.current.retry());
    await waitFor(() => expect(result.current.state.status).toBe('READY'));
    expect(attempt).toBe(2);
  });
});

it('retains the last snapshot and retries a failed background discovery with bounded delays', async () => {
  vi.useFakeTimers();
  const first = discovery('CURRENT'); const recovered = catalogHydratedDiscovery(first);
  const load = vi.fn<ProductApiPort['catalogDiscovery']>().mockResolvedValueOnce(first)
    .mockRejectedValueOnce(new Error('offline')).mockRejectedValueOnce(new Error('busy')).mockResolvedValue(recovered);
  const schema = vi.fn(async () => FILTER_SCHEMA); const runtime = runtimeWith({ filterSchema: schema, catalogDiscovery: load });
  const view = renderHook(({ revision }) => useShellDataState(runtime, revision), { initialProps: { revision: 'v1' } });
  await act(async () => {});
  view.rerender({ revision: 'v2' }); await act(async () => {});
  expect(load).toHaveBeenCalledTimes(2); expect(view.result.current.state).toMatchObject({ status: 'READY', discovery: first });
  await act(async () => { await vi.advanceTimersByTimeAsync(999); }); expect(load).toHaveBeenCalledTimes(2);
  await act(async () => { await vi.advanceTimersByTimeAsync(1); }); expect(load).toHaveBeenCalledTimes(3);
  await act(async () => { await vi.advanceTimersByTimeAsync(4000); });
  expect(view.result.current.state).toMatchObject({ discovery: recovered });
  await act(async () => { await vi.advanceTimersByTimeAsync(60_000); });
  expect(load).toHaveBeenCalledTimes(4); expect(schema).toHaveBeenCalledTimes(1);
  view.unmount();
});

it('stops automatic discovery retries and lets a later service poll resume after cooldown', async () => {
  vi.useFakeTimers();
  const first = discovery('CURRENT');
  const recovered = catalogHydratedDiscovery(first);
  const load = vi.fn<ProductApiPort['catalogDiscovery']>().mockResolvedValueOnce(first);
  for (let attempt = 0; attempt < 4; attempt++) load.mockRejectedValueOnce(new Error('offline'));
  load.mockResolvedValue(recovered);
  const runtime = runtimeWith({ filterSchema: async () => FILTER_SCHEMA, catalogDiscovery: load });
  const status = JSON.parse(readFileSync('../crates/bcsp-contracts/tests/golden/service-status-v2.json', 'utf8')) as ServiceStatusV2;
  const initialProps: { revision: string; snapshot: ServiceStatusV2 | null } = { revision: 'v1', snapshot: null };
  const view = renderHook(({ revision, snapshot }) => useShellDataState(runtime, revision, snapshot), { initialProps });
  await act(async () => {});
  view.rerender({ revision: 'v2', snapshot: status });
  await act(async () => { await vi.advanceTimersByTimeAsync(21_000); });
  expect(load).toHaveBeenCalledTimes(5);
  expect(view.result.current.state).toMatchObject({ discovery: first });
  view.rerender({ revision: 'v2', snapshot: { ...status } });
  await act(async () => { await vi.advanceTimersByTimeAsync(30_100); });
  expect(load).toHaveBeenCalledTimes(5);
  view.rerender({ revision: 'v2', snapshot: { ...status } });
  await act(async () => {});
  expect(load).toHaveBeenCalledTimes(6);
  expect(view.result.current.state).toMatchObject({ discovery: recovered });
  view.rerender({ revision: 'v2', snapshot: { ...status } });
  await act(async () => {});
  expect(load).toHaveBeenCalledTimes(6);
});
