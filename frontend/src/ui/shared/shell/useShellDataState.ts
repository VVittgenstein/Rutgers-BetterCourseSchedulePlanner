import type { ServiceStatus } from '../product/contracts/service';
import { useCallback, useEffect, useRef, useState } from 'react';

import type { CatalogDiscoveryResponseV1 } from '../product/contracts/catalog';
import type { FilterSchemaV1 } from '../product/contracts/query';
import type { ProductRuntimePort } from '../product/runtime';

export type ShellDiscoveryState =
  | 'CURRENT'
  | 'STALE_LAST_SUCCESS'
  | 'UNAVAILABLE';

interface ShellDataSnapshot {
  readonly discovery: CatalogDiscoveryResponseV1;
  readonly discoveryState: ShellDiscoveryState;
  readonly filterCount: number;
  readonly filterSchema: FilterSchemaV1;
}

export type ShellDataState =
  | { readonly status: 'LOADING' }
  | ({ readonly status: 'READY' } & ShellDataSnapshot)
  | ({ readonly status: 'EMPTY' } & ShellDataSnapshot)
  | {
      readonly status: 'ERROR';
      readonly reason: 'SHELL_DATA_REQUEST_FAILED';
      readonly message: string;
    };

export interface ShellDataResource {
  readonly retry: () => void;
  readonly state: ShellDataState;
}

function classifyDiscovery(discovery: CatalogDiscoveryResponseV1): ShellDiscoveryState {
  if (discovery.status.availability === 'CURRENT') return 'CURRENT';
  if (discovery.status.availability === 'STALE_LAST_SUCCESS') return 'STALE_LAST_SUCCESS';
  return 'UNAVAILABLE';
}

function matchesInitialDiscovery(discovery: CatalogDiscoveryResponseV1, status: ServiceStatus): boolean {
  if (status.discovery.availability !== discovery.status.availability
    || status.discovery.lastSuccess?.contentVersion !== discovery.status.lastSuccess?.contentVersion) return false;
  const key = (target: { term: string; campus: string }) => JSON.stringify([target.term, target.campus]);
  const expected = new Map<string, number>();
  for (const target of status.targets) {
    if (target.catalogContentVersion !== null) expected.set(key(target.target), target.catalogContentVersion);
    else if ('usable' in target ? target.usable : target.searchAvailable) return false;
  }
  const dictionaries = discovery.coreCodeDictionaries ?? [];
  if (dictionaries.length !== expected.size) return false;
  const subjects = discovery.subjects.flatMap(({ target, provenance }) => provenance.kind === 'CATALOG'
    ? [{ target, contentVersion: provenance.contentVersion }] : []);
  return [dictionaries, subjects].every((entries) => {
    const seen = new Set<string>();
    for (const { target, contentVersion } of entries) {
      const identity = key(target);
      if (expected.get(identity) !== contentVersion) return false;
      seen.add(identity);
    }
    return seen.size === expected.size;
  });
}

export function useShellDataState(
  runtime: ProductRuntimePort,
  discoveryRevision = 'initial',
  serviceStatus?: ServiceStatus | null,
): ShellDataResource {
  const [requestGeneration, setRequestGeneration] = useState(0);
  const [state, setState] = useState<ShellDataState>({ status: 'LOADING' });
  const lastSucceededDiscoveryRevision = useRef<string | null>(null);
  const inFlightDiscoveryRevision = useRef<string | null>(null);
  const retryOnPoll = useRef<(() => void) | null>(null);
  const firstObservedRevision = useRef<string | null>(null);
  const latestRevision = useRef(discoveryRevision);
  latestRevision.current = discoveryRevision;
  const statusRef = useRef(serviceStatus);
  statusRef.current = serviceStatus;

  const retry = useCallback(() => {
    setState({ status: 'LOADING' });
    setRequestGeneration((generation) => generation + 1);
  }, []);

  useEffect(() => {
    const abort = new AbortController();
    let active = true;
    setState({ status: 'LOADING' });
    firstObservedRevision.current = null;
    lastSucceededDiscoveryRevision.current = null;

    void Promise.resolve().then(async () => {
      if (abort.signal.aborted) return;
      const [filterSchema, discovery] = await Promise.all([
        runtime.initialFilterSchema ?? runtime.product.filterSchema(abort.signal),
        runtime.product.catalogDiscovery({ contractVersion: 1 }, abort.signal),
      ]);
      if (!active) return;
      const snapshot: ShellDataSnapshot = {
        discovery,
        discoveryState: classifyDiscovery(discovery),
        filterCount: filterSchema.fields.length,
        filterSchema,
      };
      setState({ status: 'READY', ...snapshot });
    }).catch((error: unknown) => {
      if (!active || abort.signal.aborted) return;
      setState({
        status: 'ERROR',
        reason: 'SHELL_DATA_REQUEST_FAILED',
        message: error instanceof Error ? error.message : 'Unknown shell data error',
      });
    });

    return () => {
      active = false;
      abort.abort();
    };
  }, [requestGeneration, runtime]);

  useEffect(() => {
    if (discoveryRevision === 'unobserved') return;
    firstObservedRevision.current ??= discoveryRevision;
    if (state.status === 'LOADING' || state.status === 'ERROR') return;
    if (lastSucceededDiscoveryRevision.current === discoveryRevision) return;
    const status = statusRef.current;
    if (lastSucceededDiscoveryRevision.current === null && firstObservedRevision.current === discoveryRevision
      && (!status || matchesInitialDiscovery(state.discovery, status))) {
      lastSucceededDiscoveryRevision.current = discoveryRevision;
      return;
    }

    const abort = new AbortController();
    const delays = [1000, 4000, 16000];
    let failures = 0;
    let retryAt = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const hydrate = async () => {
      if (abort.signal.aborted || Date.now() < retryAt || inFlightDiscoveryRevision.current === discoveryRevision
        || lastSucceededDiscoveryRevision.current === discoveryRevision) return;
      inFlightDiscoveryRevision.current = discoveryRevision;
      try {
        const discovery = await runtime.product.catalogDiscovery({ contractVersion: 1 }, abort.signal);
        if (abort.signal.aborted || latestRevision.current !== discoveryRevision) return;
        lastSucceededDiscoveryRevision.current = discoveryRevision;
        setState((current) => current.status === 'READY' || current.status === 'EMPTY'
          ? { ...current, status: 'READY', discovery, discoveryState: classifyDiscovery(discovery) } : current);
      } catch {
        if (abort.signal.aborted) return;
        const delay = delays[failures++];
        retryAt = Date.now() + (delay ?? 30_000);
        if (delay !== undefined) timer = setTimeout(() => void hydrate(), delay);
      } finally {
        if (!abort.signal.aborted) inFlightDiscoveryRevision.current = null;
      }
    };
    retryOnPoll.current = hydrate;
    void hydrate();
    return () => {
      abort.abort();
      clearTimeout(timer);
      retryOnPoll.current = null;
      inFlightDiscoveryRevision.current = null;
    };
  }, [discoveryRevision, runtime, state.status, requestGeneration]);

  useEffect(() => { retryOnPoll.current?.(); }, [serviceStatus]);

  return { retry, state };
}
