// @vitest-environment jsdom

import { act, cleanup, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { BcspI18nProvider } from '../src/ui/shared/i18n/runtime';
import { watchIntentText } from '../src/ui/local/i18n/catalog';
import { AppRouterProvider } from '../src/ui/shared/routing';
import type {
  ProductApiPort,
  ProductRuntimePort,
  SectionKey,
  TraceId,
  WatchClientCommandV1,
  WatchClientPort,
  WatchConnectionState,
  WatchRecoveryState,
  WatchPolicyV1,
  WatchServerEventV1,
  WsServerEnvelope,
} from '../src/ui/shared/product';
import {
  LiveWatchProvider,
  SectionSelectionAction,
  WatchWorkspace,
  useLiveWatch,
  type LiveWatchValue,
} from '../src/ui/shared/watch';
import { createLocalDesiredWatchApi } from '../src/ui/local/desired';
import { WatchAudioController } from '../src/ui/shared/watch/audio';

const SECTION: SectionKey = { term: 'T2030F', campus: 'NB', index: '00001' };
const OTHER: SectionKey = { term: 'T2030F', campus: 'NB', index: '00002' };
const POLICY: WatchPolicyV1 = {
  notificationMode: 'ONE_SHOT',
  maxAudible: 3,
  continuousDuration: { kind: 'FINITE', seconds: 600 },
};
const WATCH_ID = '00000000-0000-4000-8000-0000000000a1';

interface EntryOptions {
  readonly policy?: WatchPolicyV1 | null;
  readonly revision?: number;
  readonly epoch?: number;
  readonly running?: boolean;
  readonly pendingDisarm?: boolean;
}

function entry(section: SectionKey, options: EntryOptions = {}) {
  const revision = options.revision ?? 1;
  const epoch = options.epoch ?? 1;
  const policy = options.policy === undefined ? POLICY : options.policy;
  return {
    section,
    policy,
    revision,
    materializationEpoch: epoch,
    materialized: options.running === true
      ? {
        authorityGeneration: 1,
        revision,
        materializationEpoch: epoch,
        policy: policy ?? POLICY,
        activeWatchId: WATCH_ID,
      }
      : null,
    pendingDisarm: options.pendingDisarm ?? false,
    blockedOnSlot: false,
    failure: null,
  };
}

function snapshot(entries: readonly unknown[], generation = 1) {
  return { contractVersion: 1, authorityGeneration: generation, entries };
}

function committed(state: unknown, revision = 2) {
  return {
    contractVersion: 1,
    outcome: 'COMMITTED',
    replayed: false,
    authorityGeneration: 1,
    currentRevision: null,
    maximum: null,
    committed: { revision, materializationEpoch: revision, epochChanged: true },
    state,
  };
}

function ok(data: unknown, status = 200): Response {
  return new Response(JSON.stringify({ protocolVersion: 1, data }), {
    headers: { 'content-type': 'application/json' },
    status,
  });
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((resolvePromise) => {
    resolve = resolvePromise;
  });
  return { promise, resolve };
}

class FakeWatch implements WatchClientPort {
  state: WatchConnectionState = 'OPEN';
  lastContactAt: number | null = null;
  recovery: WatchRecoveryState = { phase: 'IDLE', attempt: 0, nextAttemptAt: null };
  readonly #recoveryListeners = new Set<(state: WatchRecoveryState) => void>();
  readonly #contactListeners = new Set<(at: number) => void>();

  subscribeRecovery(listener: (state: WatchRecoveryState) => void): () => void {
    this.#recoveryListeners.add(listener);
    return () => this.#recoveryListeners.delete(listener);
  }

  subscribeContact(listener: (at: number) => void): () => void {
    this.#contactListeners.add(listener);
    return () => this.#contactListeners.delete(listener);
  }

  /** Drives the recovery phase the way the real transport would. */
  recover(state: WatchRecoveryState): void {
    this.recovery = state;
    this.#recoveryListeners.forEach((listener) => listener(state));
  }

  /** The server proving it is there, at this moment. */
  contact(at: number): void {
    this.lastContactAt = at;
    this.#contactListeners.forEach((listener) => listener(at));
  }
  readonly commands: WatchClientCommandV1[] = [];
  readonly connect = vi.fn(() => undefined);
  readonly disconnect = vi.fn(() => undefined);
  readonly #events = new Set<(envelope: WsServerEnvelope<WatchServerEventV1>) => void>();
  readonly #states = new Set<(state: WatchConnectionState) => void>();
  #message = 0;

  send(command: WatchClientCommandV1): TraceId {
    this.commands.push(command);
    this.#message += 1;
    return `00000000-0000-4000-8000-${this.#message.toString(16).padStart(12, '0')}`;
  }

  emit(payload: WatchServerEventV1): void {
    this.#message += 1;
    const envelope = {
      protocolVersion: 1,
      messageId: `00000000-0000-4000-8000-${this.#message.toString(16).padStart(12, '0')}`,
      payload,
    } as unknown as WsServerEnvelope<WatchServerEventV1>;
    for (const listener of this.#events) listener(envelope);
  }

  subscribe(listener: (envelope: WsServerEnvelope<WatchServerEventV1>) => void): () => void {
    this.#events.add(listener);
    return () => this.#events.delete(listener);
  }

  subscribeState(listener: (state: WatchConnectionState) => void): () => void {
    this.#states.add(listener);
    return () => this.#states.delete(listener);
  }

  setState(state: WatchConnectionState): void {
    this.state = state;
    for (const listener of this.#states) listener(state);
  }
}

function unexpected(): never {
  throw new Error('unexpected product API call');
}

const COUNTS = { attempted: 1, succeeded: 1, failed: 0, empty: 0 };
const FRESHNESS = {
  state: 'UNKNOWN' as const,
  observedAt: null,
  freshUntil: null,
  lastKnownGoodAgeSeconds: null,
  uncertainty: 'NEVER_OBSERVED' as const,
};
const SNAPSHOT = {
  runCounts: COUNTS,
  todayCounts: COUNTS,
  rutgersDay: '2030-01-01',
  dayTimezone: 'America/New_York' as const,
};

function productApi(): ProductApiPort {
  return {
    catalogDiscovery: unexpected,
    courseDetail: unexpected,
    filterSchema: unexpected,
    filterOptions: unexpected,
    validateDynamicFilters: unexpected,
    serviceStatus: unexpected,
    openSectionStatus: vi.fn(async ({ sectionKey }) => ({
      contractVersion: 1 as const,
      sectionKey,
      state: 'UNKNOWN' as const,
      lastObservationId: null,
      catalogContentVersion: 1,
      freshness: FRESHNESS,
      schedulerLagMilliseconds: 0,
      counterSnapshot: SNAPSHOT,
    })),
    openStatus: vi.fn(async ({ batch }) => ({
      contractVersion: 1 as const,
      batch,
      catalogContentVersion: 1,
      latestAttempt: null,
      latestFailure: null,
      lastValidObservation: null,
      lastBodyChangeAt: null,
      lastStateChangeAt: null,
      freshness: FRESHNESS,
      scheduler: {
        lane: 'GENERAL' as const,
        requestedGeneralIntervalSeconds: 30,
        requestedEffectiveIntervalSeconds: 30,
        activeWatchCount: 0,
        nextDueAt: null,
        inFlight: false,
        schedulerLagMilliseconds: 0,
        actualStartToStartIntervalMilliseconds: null,
        failureStreak: 0,
      },
      circuit: {
        state: 'CLOSED' as const,
        reason: null,
        openedAt: null,
        retryAt: null,
        diagnosticRecheckRequired: false,
      },
      counterSnapshot: SNAPSHOT,
    })),
    searchCourses: unexpected,

    sectionDetail: unexpected,
  } satisfies ProductApiPort;
}

function silentAudio(): WatchAudioController {
  return new (class {
    unlock = vi.fn(async () => 'READY' as const);
    play = vi.fn(() => 'STARTED' as const);
    preview = vi.fn(() => 'STARTED' as const);
    startContinuous = vi.fn(() => 'STARTED' as const);
    stopContinuous = vi.fn();
    dispose = vi.fn();
    subscribeState = vi.fn(() => () => undefined);
    heal = vi.fn(async () => null);
  })() as unknown as WatchAudioController;
}

interface Call {
  readonly method: string;
  readonly body: unknown;
}

/**
 * A local authority whose answers a test resolves by hand.
 *
 * The reordering these tests are about is invisible with immediate
 * responses: every answer arrives in the order it was asked for, so any
 * implementation looks correct. Holding one open is the only way to ask
 * whether a stale answer can overwrite a fresh one.
 */
function authority() {
  const calls: Call[] = [];
  const responders: ((call: Call) => Promise<Response>)[] = [];
  const fetchImplementation = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    const call: Call = {
      method: init?.method ?? 'GET',
      body: typeof init?.body === 'string' ? JSON.parse(init.body) as unknown : null,
    };
    calls.push(call);
    const responder = responders.length > 1 ? responders.shift() : responders[0];
    if (responder === undefined) throw new Error('no responder queued');
    return await responder(call);
  }) as unknown as typeof fetch;
  return {
    calls,
    fetchImplementation,
    queue(...next: readonly ((call: Call) => Promise<Response>)[]) {
      responders.push(...next);
    },
    writes: () => calls.filter((call) => call.method === 'PUT'),
    reads: () => calls.filter((call) => call.method === 'GET'),
  };
}

/** One row of the watch desk's managed list, by Section index. */
function deskRow(section: SectionKey): HTMLElement {
  const list = document.querySelector('.watch-workspace__list');
  if (list === null) throw new Error('the watch desk rendered no managed list');
  const row = within(list as HTMLElement).getByText(section.index).closest('li');
  if (row === null) throw new Error(`the watch desk has no row for ${section.index}`);
  return row;
}

function Probe({ publish }: { readonly publish: (value: LiveWatchValue) => void }) {
  publish(useLiveWatch());
  return null;
}

interface DeskOptions {
  readonly selected?: readonly SectionKey[];
  readonly sections?: readonly SectionKey[];
}

function desk(
  fetchImplementation: typeof fetch,
  options: DeskOptions = {},
) {
  const intent = createLocalDesiredWatchApi({
    fetch: fetchImplementation,
    session: () => '00000000-0000-4000-8000-00000000f00d',
  });
  const watch = new FakeWatch();
  const runtime: ProductRuntimePort = { product: productApi(), watch, dispose: vi.fn() };
  let current: LiveWatchValue | null = null;
  const result = render(
    <AppRouterProvider initialPath="/">
      <BcspI18nProvider initialLocale="en-US">
        <LiveWatchProvider
          audio={silentAudio()}
          initialSelected={options.selected ?? [SECTION]}
          intent={intent}
          intentText={watchIntentText('en-US')}
          runtime={runtime}
        >
          <div aria-label="Section selection fixtures">
            {(options.sections ?? []).map((sectionKey) => (
              <SectionSelectionAction key={sectionKey.index} sectionKey={sectionKey} />
            ))}
          </div>
          <WatchWorkspace />
          <Probe publish={(value) => { current = value; }} />
        </LiveWatchProvider>
      </BcspI18nProvider>
    </AppRouterProvider>,
  );
  return {
    ...result,
    watch,
    value() {
      if (current === null) throw new Error('LiveWatch context was not published');
      return current;
    },
  };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('one ordered domain for every authority answer', () => {
  it('never lets an older read put back intent a newer write removed', async () => {
    const server = authority();
    const held = deferred<void>();
    // The mount read, then a read that is held open, then the STOP.
    server.queue(
      async () => ok(snapshot([entry(SECTION, { running: true })])),
      async () => {
        await held.promise;
        // The state as it was BEFORE the stop: this is the answer that must
        // not be allowed to reappear on top of the tombstone.
        return ok(snapshot([entry(SECTION, { running: true })]));
      },
      async () => ok(committed(snapshot([
        entry(SECTION, { policy: null, revision: 2, epoch: 2 }),
      ]))),
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    let refreshed: Promise<void> | null = null;
    let stopped: Promise<boolean> | null = null;
    await act(async () => {
      refreshed = view.value().refreshIntent();
      stopped = view.value().setSectionIntent(SECTION, null);
      // Let anything that would race actually race.
      await Promise.resolve();
      await Promise.resolve();
      held.resolve();
      await refreshed;
      await stopped;
    });

    expect(view.value().intentStateFor(SECTION)).toBe('NOT_WATCHING');
    expect(view.value().intent?.entries[0]?.policy).toBeNull();
    expect(server.writes()).toHaveLength(1);
  });

  it('never lets an older write put back a section a newer write removed', async () => {
    const server = authority();
    const held = deferred<void>();
    const stopped = new Set<string>();
    server.queue(
      async () => ok(snapshot([
        entry(SECTION, { running: true }),
        entry(OTHER, { running: true }),
      ])),
      async (call) => {
        const payload = (call.body as { payload: { section: SectionKey } }).payload;
        stopped.add(payload.section.index);
        const state = snapshot([
          entry(SECTION, stopped.has(SECTION.index)
            ? { policy: null, revision: 3, epoch: 3 }
            : { running: true }),
          entry(OTHER, stopped.has(OTHER.index)
            ? { policy: null, revision: 4, epoch: 4 }
            : { running: true }),
        ]);
        // The FIRST write is the one held open, so an implementation that
        // sends both at once applies the second answer and then the first.
        if (payload.section.index === SECTION.index) await held.promise;
        return ok(committed(state, payload.section.index === SECTION.index ? 3 : 4));
      },
    );
    const view = desk(server.fetchImplementation, { selected: [SECTION, OTHER] });
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('WATCHING'));

    await act(async () => {
      const first = view.value().setSectionIntent(SECTION, null);
      const second = view.value().setSectionIntent(OTHER, null);
      await Promise.resolve();
      await Promise.resolve();
      held.resolve();
      await first;
      await second;
    });

    expect(view.value().intentStateFor(SECTION)).toBe('NOT_WATCHING');
    expect(view.value().intentStateFor(OTHER)).toBe('NOT_WATCHING');
  });

  it('re-reads through the same domain when a retry finally arms the watch', async () => {
    const server = authority();
    server.queue(
      async () => ok(snapshot([entry(SECTION)])),
      async () => ok(snapshot([entry(SECTION, { running: true })])),
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('PREPARING'));

    // The server armed it in the background. The only thing that says so is
    // the owner's START_RESULT, which is not addressed to this page.
    await act(async () => {
      view.watch.emit({
        type: 'START_RESULT',
        result: {
          contractVersion: 1,
          activeWatchCount: 1,
          items: [{
            status: 'ACTIVE',
            sectionKey: SECTION,
            activeWatchId: WATCH_ID,
            startedAt: '2030-01-01T00:00:00.000Z',
          }],
        },
      } as WatchServerEventV1);
    });

    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));
  });

  it('stops showing a watch as running after an unexpected stop', async () => {
    const server = authority();
    server.queue(
      async () => ok(snapshot([entry(SECTION, { running: true })])),
      async () => ok(snapshot([entry(SECTION)])),
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    await act(async () => {
      view.watch.emit({
        type: 'WATCH_STOPPED',
        stopped: {
          contractVersion: 1,
          activeWatchId: WATCH_ID,
          sectionKey: SECTION,
          reason: 'TERM_OUT_OF_RANGE',
          stoppedAt: '2030-01-01T00:00:00.000Z',
        },
      } as WatchServerEventV1);
    });

    await waitFor(() => expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING'));
  });
});

describe('a page that joined late still sees what is running', () => {
  it('counts, describes and can act on a watch it never saw start', async () => {
    const server = authority();
    server.queue(async () => ok(snapshot([entry(SECTION, { running: true })])));
    const view = desk(server.fetchImplementation, { sections: [SECTION] });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    // No START_RESULT ever reached this page.
    expect(view.watch.commands).toEqual([]);
    expect(view.value().intent?.entries[0]?.running?.activeWatchId).toBe(WATCH_ID);
    expect(view.value().active).toHaveLength(1);
    expect(view.value().active[0]?.activeWatchId).toBe(WATCH_ID);
    expect(view.value().isActive(SECTION)).toBe(true);
    // The connection line, the top count and the audio prompt all read from
    // the same list, so all three say the same thing.
    expect(screen.getByText('Watching 1 Section (sound muted)')).toBeTruthy();
    const metric = screen.getByText('Active').closest('.bcsp-metric');
    expect(within(metric as HTMLElement).getByText('1')).toBeTruthy();

    // The episode controls for that watch are reachable, addressed by the id
    // the authority read carried -- not by a START frame this page never saw.
    const row = deskRow(SECTION);
    const clear = within(row).getByRole('button', {
      name: 'Reset count',
    });
    act(() => { clear.click(); });
    expect(view.watch.commands).toEqual([{
      type: 'RESET_AUDIBLE_COUNT',
      watch: { activeWatchId: WATCH_ID, sectionKey: SECTION },
    }]);

    // And the section cannot be quietly taken off the only list it can be
    // stopped from.
    expect(view.value().isRemovable(SECTION)).toBe(false);
    const fixtures = screen.getByLabelText('Section selection fixtures');
    expect(within(fixtures).queryByRole('button')).toBeNull();
    expect(within(fixtures).getByRole('link').getAttribute('href')).toBe('/watch');
    act(() => { view.value().remove(SECTION); });
    expect(view.value().selected).toHaveLength(1);
  });

  it.each([
    ['a read that has not answered yet', false],
    ['a read that failed', true],
  ])('fails closed while the authority is unreadable: %s', async (_label, fail) => {
    const server = authority();
    const held = deferred<void>();
    server.queue(async () => {
      await held.promise;
      if (fail) return new Response('nope', { status: 500 });
      return ok(snapshot([entry(SECTION, { running: true })]));
    });
    const view = desk(server.fetchImplementation, { sections: [SECTION] });
    if (fail) {
      await act(async () => {
        held.resolve();
        await Promise.resolve();
      });
      await waitFor(() => expect(view.value().intentStatus).toBe('FAILED'));
    }

    expect(view.value().isRemovable(SECTION)).toBe(false);
    act(() => { view.value().remove(SECTION); });
    expect(view.value().selected).toHaveLength(1);
    const fixtures = screen.getByLabelText('Section selection fixtures');
    expect(within(fixtures).queryByRole('button')).toBeNull();
    expect(within(fixtures).getByRole('link').getAttribute('href')).toBe('/watch');
    if (!fail) held.resolve();
  });

  it('shows and can stop a saved watch that is no longer in the selection', async () => {
    const server = authority();
    server.queue(
      async () => ok(snapshot([entry(OTHER, { running: true })])),
      async () => ok(committed(snapshot([
        entry(OTHER, { policy: null, revision: 2, epoch: 2 }),
      ]))),
    );
    // The user's selection knows nothing about OTHER. The server does.
    const view = desk(server.fetchImplementation, { selected: [] });
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('WATCHING'));

    expect(screen.getByText('Saved watch')).toBeTruthy();
    const stop = within(deskRow(OTHER)).getByRole('button', { name: 'Stop' });
    await act(async () => { stop.click(); });

    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('NOT_WATCHING'));
    expect(server.writes()).toHaveLength(1);
  });
});

describe('the queue orders answers, it does not re-base gestures', () => {
  it('never lets a queued gesture start the watch the one before it stopped', async () => {
    const server = authority();
    const held = deferred<void>();
    // The mount read; the STOP, held open; then whatever the second gesture
    // turns out to be.
    server.queue(
      async () => ok(snapshot([entry(SECTION, { running: true })])),
      async () => {
        await held.promise;
        return ok(committed(snapshot([
          entry(SECTION, { policy: null, revision: 2, epoch: 2 }),
        ]), 2));
      },
      async (call) => {
        // A real authority: the compare-and-swap is what decides, and it is
        // decided HERE rather than asserted here, so a re-based gesture is
        // not merely detected but actually applied -- putting the watch the
        // user stopped back, which is the failure this test is about.
        const payload = (call.body as { payload: { basedOnRevision: number } }).payload;
        if (payload.basedOnRevision !== 1) {
          return ok(committed(snapshot([entry(SECTION, { revision: 3, epoch: 3 })]), 3));
        }
        return ok({
          contractVersion: 1,
          outcome: 'STALE_REVISION',
          replayed: false,
          authorityGeneration: 1,
          currentRevision: 2,
          maximum: null,
          committed: null,
          state: null,
        }, 409);
      },
      async () => ok(snapshot([entry(SECTION, { policy: null, revision: 2, epoch: 2 })])),
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    // Both gestures are made against rev1: the user pressed Stop, then --
    // before it came back -- applied a policy to the same Section.
    let stopped = false;
    let applied = true;
    await act(async () => {
      const stopping = view.value().setSectionIntent(SECTION, null);
      const second = view.value().setSectionIntent(SECTION, POLICY);
      held.resolve();
      [stopped, applied] = await Promise.all([stopping, second]);
    });

    expect(stopped).toBe(true);
    expect(applied).toBe(false);
    // Two writes and no third: a refusal is re-read, never replayed.
    const writes = server.writes();
    expect(writes).toHaveLength(2);
    expect(
      (writes[1]?.body as { payload: { basedOnRevision: number } }).payload.basedOnRevision,
    ).toBe(1);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('NOT_WATCHING'));
    expect(view.value().intent?.entries[0]?.policy).toBeNull();
  });

  it('still submits two different sections against the state the user saw', async () => {
    const server = authority();
    server.queue(
      async () => ok(snapshot([entry(SECTION, { policy: null }), entry(OTHER, { policy: null })])),
      async () => ok(committed(snapshot([
        entry(SECTION, { revision: 2, epoch: 2 }),
        entry(OTHER, { policy: null }),
      ]), 2)),
      async () => ok(committed(snapshot([
        entry(SECTION, { revision: 2, epoch: 2 }),
        entry(OTHER, { revision: 3, epoch: 3 }),
      ]), 3)),
    );
    const view = desk(server.fetchImplementation, { selected: [SECTION, OTHER] });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('NOT_WATCHING'));

    let settled: readonly boolean[] = [];
    await act(async () => {
      const first = view.value().setSectionIntent(SECTION, POLICY);
      const second = view.value().setSectionIntent(OTHER, POLICY);
      settled = await Promise.all([first, second]);
    });

    expect(settled).toEqual([true, true]);
    const writes = server.writes();
    expect(writes).toHaveLength(2);
    for (const write of writes) {
      expect(
        (write.body as { payload: { basedOnRevision: number } }).payload.basedOnRevision,
      ).toBe(1);
    }
  });
});

describe('physical proof withdraws the green light immediately', () => {
  it('stops showing a watch as running before the re-read comes back', async () => {
    const server = authority();
    const held = deferred<void>();
    server.queue(
      async () => ok(snapshot([entry(SECTION, { running: true })])),
      async () => {
        // Never resolves for the lifetime of the assertions: a read that
        // hangs must not be what stands between the user and the truth.
        await held.promise;
        return ok(snapshot([entry(SECTION)]));
      },
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));
    expect(view.value().active).toHaveLength(1);

    await act(async () => {
      view.watch.emit({
        type: 'WATCH_STOPPED',
        stopped: {
          contractVersion: 1,
          activeWatchId: WATCH_ID,
          sectionKey: SECTION,
          reason: 'TERM_OUT_OF_RANGE',
          stoppedAt: '2030-01-01T00:00:00.000Z',
        },
      } as WatchServerEventV1);
    });

    expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING');
    expect(view.value().active).toHaveLength(0);
    expect(view.value().isActive(SECTION)).toBe(false);
    expect(within(deskRow(SECTION)).queryByText('Watching')).toBeNull();
    // The row is still there, and the intent is still the user's.
    expect(view.value().intent?.entries[0]?.policy).not.toBeNull();
    held.resolve();
  });

  it.each([['CLOSED'], ['ERROR']] as const)(
    'stops showing a watch as running once the socket is %s',
    async (state) => {
      const server = authority();
      server.queue(async () => ok(snapshot([entry(SECTION, { running: true })])));
      const view = desk(server.fetchImplementation);
      await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

      await act(async () => { view.watch.setState(state); });

      // No further read was even asked for: the page can say this much on its
      // own, and saying it later would mean saying nothing now.
      expect(server.reads()).toHaveLength(1);
      expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING');
      expect(view.value().active).toHaveLength(0);
      expect(within(deskRow(SECTION)).queryByText('Watching')).toBeNull();
    },
  );

  it('keeps a saved row reachable across a failed read and restores it after', async () => {
    const server = authority();
    server.queue(
      async () => ok(snapshot([entry(OTHER, { running: true })])),
      async () => new Response('nope', { status: 500 }),
      async () => ok(snapshot([entry(OTHER, { running: true })])),
      async () => ok(committed(snapshot([
        entry(OTHER, { policy: null, revision: 2, epoch: 2 }),
      ]))),
    );
    // The user's selection knows nothing about OTHER. The server does.
    const view = desk(server.fetchImplementation, { selected: [] });
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('WATCHING'));

    await act(async () => { await view.value().refreshIntent(); });

    // The read failed, so nothing is green and nothing is counted...
    expect(view.value().intentStatus).toBe('FAILED');
    expect(view.value().active).toHaveLength(0);
    expect(view.value().intentStateFor(OTHER)).toBeNull();
    // ...but the row is still on screen, because it is the only place this
    // watch can ever be stopped from.
    const row = deskRow(OTHER);
    expect(within(row).getByText('Watch state unreadable')).toBeTruthy();
    expect(within(row).getByText('Saved watch')).toBeTruthy();
    // And nothing on it may be submitted against a revision nobody can vouch
    // for, or quietly removed.
    expect(view.value().isRemovable(OTHER)).toBe(false);
    expect(within(row).getByRole('button', { name: 'Remove' }).hasAttribute('disabled')).toBe(true);
    expect(server.writes()).toHaveLength(0);

    // A successful read restores the real controls.
    await act(async () => { await view.value().refreshIntent(); });
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('WATCHING'));
    const stop = within(deskRow(OTHER)).getByRole('button', { name: 'Stop' });
    await act(async () => { stop.click(); });
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('NOT_WATCHING'));
  });
});

describe('one press of a batch button is one basis', () => {
  it('starts every selected section against the revisions the click was made on', async () => {
    const server = authority();
    // The state another tab leaves behind before the atomic compare:
    // SECTION started, and OTHER moved on to revision 5 by somebody else.
    const moved = () => snapshot([
      entry(SECTION, { revision: 2, epoch: 2 }),
      entry(OTHER, { policy: null, revision: 5, epoch: 5 }),
    ]);
    server.queue(
      async () => ok(snapshot([
        entry(SECTION, { policy: null }),
        entry(OTHER, { policy: null }),
      ])),
      async (call) => call.method === 'GET' ? ok(moved()) : ok({
          contractVersion: 1,
          outcome: 'STALE_REVISION',
          replayed: false,
          authorityGeneration: 1,
          currentRevision: 5,
          maximum: null,
          committed: null,
          state: null,
        }, 409),
    );
    const view = desk(server.fetchImplementation, { selected: [SECTION, OTHER] });
    await waitFor(() => expect(view.value().intentStatus).toBe('READY'));

    const start = screen.getByRole('button', { name: 'Start selected · 2' });
    await act(async () => { start.click(); });
    await waitFor(() => expect(server.writes()).toHaveLength(1));

    const batch = (server.writes()[0]?.body as {
      readonly payload: {
        readonly authorityGeneration: number;
        readonly items: readonly { readonly basedOnRevision: number }[];
      };
    }).payload;
    expect(batch.items.map(({ basedOnRevision }) => basedOnRevision)).toEqual([1, 1]);
    expect(batch.authorityGeneration).toBe(1);
    // Refused atomically, re-read, and never resubmitted.
    await waitFor(() => expect(server.reads().length).toBeGreaterThan(1));
    expect(server.writes()).toHaveLength(1);
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('NOT_WATCHING'));
  });

  it('applies a policy against the generation the click was made on', async () => {
    const server = authority();
    // The authority rotated before the atomic compare: generation 2, every
    // row renumbered.
    const rotated = {
      contractVersion: 1,
      authorityGeneration: 2,
      entries: [
        { ...entry(SECTION, { running: true }), revision: 1, materializationEpoch: 1 },
        { ...entry(OTHER, { running: true }), revision: 2, materializationEpoch: 2 },
      ],
    };
    server.queue(
      async () => ok(snapshot([
        entry(SECTION, { running: true }),
        entry(OTHER, { running: true, revision: 2, epoch: 2 }),
      ])),
      async (call) => call.method === 'GET' ? ok(rotated) : ok({
          contractVersion: 1,
          outcome: 'STALE_GENERATION',
          replayed: false,
          authorityGeneration: 2,
          currentRevision: null,
          maximum: null,
          committed: null,
          state: null,
        }, 409),
    );
    const view = desk(server.fetchImplementation, { selected: [SECTION, OTHER] });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    const apply = screen.getByRole('button', { name: 'Apply policy to active' });
    await act(async () => { apply.click(); });
    await waitFor(() => expect(server.writes()).toHaveLength(1));

    const generations = server.writes().map((write) => (write.body as {
      readonly payload: { readonly authorityGeneration: number };
    }).payload.authorityGeneration);
    expect(generations).toEqual([1]);
    // The batch was refused and re-read. It was not rebased onto generation 2.
    await waitFor(() => expect(server.reads().length).toBeGreaterThan(1));
    expect(server.writes()).toHaveLength(1);
  });
});

describe('a mutation whose outcome is unknown withdraws what it was about', () => {
  it('keeps a lost START addressable, ungreen and unsubmittable until a read lands', async () => {
    const server = authority();
    const held = deferred<void>();
    const running = () => snapshot([entry(SECTION, { revision: 2, epoch: 2, running: true })]);
    server.queue(
      async () => ok(snapshot([entry(SECTION, { policy: null })])),
      async (call) => {
        // The write reaches the server and is applied; only the answer is
        // lost. Everything after it is a read that never comes back.
        if (call.method === 'PUT') throw new TypeError('the response was lost');
        await held.promise;
        return ok(running());
      },
    );
    // Not in the user's selection: the desk row exists only because the page
    // has something outstanding about this Section.
    const view = desk(server.fetchImplementation, { selected: [] });
    await waitFor(() => expect(view.value().intentStatus).toBe('READY'));
    expect(document.querySelector('.watch-workspace__list')).toBeNull();

    await act(async () => {
      void view.value().setSectionIntent(SECTION, POLICY);
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(server.reads()).toHaveLength(2));

    // The row is on the desk, because the watch may already be running.
    const row = deskRow(SECTION);
    expect(within(row).queryByText('Watching')).toBeNull();
    expect(view.value().active).toHaveLength(0);
    expect(view.value().isActive(SECTION)).toBe(false);
    // And nothing on it may be acted on while the answer is unknown.
    expect(view.value().isRemovable(SECTION)).toBe(false);
    act(() => { view.value().remove(SECTION); });
    let resubmitted = true;
    await act(async () => { resubmitted = await view.value().setSectionIntent(SECTION, POLICY); });
    expect(resubmitted).toBe(false);
    expect(server.writes()).toHaveLength(1);
    expect(server.reads()).toHaveLength(2);

    // The read finally lands, and the page adopts what the server really has.
    await act(async () => {
      held.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));
    expect(server.writes()).toHaveLength(1);
  });

  it('withdraws the green light on a lost STOP before the re-read comes back', async () => {
    const server = authority();
    const held = deferred<void>();
    server.queue(
      async () => ok(snapshot([entry(SECTION, { running: true })])),
      async (call) => {
        if (call.method === 'PUT') throw new TypeError('the response was lost');
        await held.promise;
        return ok(snapshot([entry(SECTION, { policy: null, revision: 2, epoch: 2 })]));
      },
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    await act(async () => {
      void view.value().setSectionIntent(SECTION, null);
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(server.reads()).toHaveLength(2));

    expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING');
    expect(view.value().active).toHaveLength(0);
    expect(within(deskRow(SECTION)).queryByText('Watching')).toBeNull();
    expect(view.value().isRemovable(SECTION)).toBe(false);
    // The gesture is never sent again on the page's own initiative.
    expect(server.writes()).toHaveLength(1);

    await act(async () => {
      held.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('NOT_WATCHING'));
    expect(server.writes()).toHaveLength(1);
  });

  it('refuses a second gesture made after the first one was already sent', async () => {
    const server = authority();
    const held = deferred<void>();
    server.queue(
      async () => ok(snapshot([entry(SECTION, { running: true })])),
      async (call) => {
        if (call.method === 'GET') return ok(snapshot([entry(SECTION, { running: true })]));
        await held.promise;
        return ok(committed(snapshot([
          entry(SECTION, { policy: null, revision: 2, epoch: 2 }),
        ]), 2));
      },
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    let stopping: Promise<boolean> | null = null;
    await act(async () => {
      stopping = view.value().setSectionIntent(SECTION, null);
      // Let the queued operation reach the front and actually send.
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(server.writes()).toHaveLength(1);

    // The STOP is in flight and nobody knows what it did. A gesture made now
    // is a decision about a state that may no longer exist -- unlike two
    // gestures queued before either was sent, which the authority itself
    // settles by refusing the second.
    let second = true;
    await act(async () => { second = await view.value().setSectionIntent(SECTION, POLICY); });
    expect(second).toBe(false);
    expect(server.writes()).toHaveLength(1);

    await act(async () => {
      held.resolve();
      await stopping;
    });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('NOT_WATCHING'));
  });

  it('refuses a second gesture made in the same turn as the first, before any render', async () => {
    const server = authority();
    const held = deferred<void>();
    server.queue(
      // A tombstone: nothing is running, and nothing is tearing down, so the
      // row IS removable right up until the START goes out.
      async () => ok(snapshot([entry(SECTION, { policy: null })])),
      async (call) => {
        if (call.method === 'GET') return ok(snapshot([entry(SECTION, { policy: null })]));
        await held.promise;
        return ok(committed(snapshot([
          entry(SECTION, { revision: 2, epoch: 2, running: true }),
        ]), 2));
      },
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStatus).toBe('READY'));
    expect(view.value().isRemovable(SECTION)).toBe(true);

    // Everything below happens inside ONE act, so React has not re-rendered
    // since the request went out. A gate reading anything an effect
    // maintains still says this Section is free -- which is the window the
    // user is actually in when they press twice, or press and then Remove.
    let second: boolean | 'PENDING' = 'PENDING';
    await act(async () => {
      void view.value().setSectionIntent(SECTION, POLICY);
      // Let the queued operation reach the front and actually send.
      await Promise.resolve();
      await Promise.resolve();
      expect(server.writes()).toHaveLength(1);

      // A second gesture and a Remove, in the same turn, with the first
      // answer still outstanding.
      void view.value().setSectionIntent(SECTION, POLICY).then((value) => { second = value; });
      await Promise.resolve();
      await Promise.resolve();
      view.value().remove(SECTION);
    });

    // The row the START may already have armed a watch for is still on the
    // desk, and still selected: removing it would have taken away the only
    // control that could ever stop it.
    expect(view.value().isSelected(SECTION)).toBe(true);
    expect(deskRow(SECTION)).toBeTruthy();
    expect(view.value().isRemovable(SECTION)).toBe(false);
    expect(second).toBe(false);
    expect(server.writes()).toHaveLength(1);

    // The first answer lands, and only then is the Section usable again.
    await act(async () => {
      held.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));
    expect(server.writes()).toHaveLength(1);
  });

  it('keeps a row whose teardown is still running across a failed read', async () => {
    const server = authority();
    server.queue(
      async () => ok(snapshot([
        entry(OTHER, { policy: null, revision: 2, epoch: 2, pendingDisarm: true }),
      ])),
      async () => new Response('nope', { status: 500 }),
    );
    // The user never selected it, and the server no longer wants it -- but
    // its physical watch has not gone, so it is still the only thing that
    // can be pressed to stop it.
    const view = desk(server.fetchImplementation, { selected: [] });
    await waitFor(() => expect(view.value().intentStateFor(OTHER)).toBe('STOPPING'));
    expect(view.value().intentSaved.map((section) => section.index)).toEqual([OTHER.index]);

    await act(async () => { await view.value().refreshIntent(); });

    expect(view.value().intentStatus).toBe('FAILED');
    const row = deskRow(OTHER);
    expect(within(row).getByText('Watch state unreadable')).toBeTruthy();
    expect(view.value().isRemovable(OTHER)).toBe(false);
  });
});

describe('a closed socket is a cutoff over every answer, not a list of sections', () => {
  it.each([
    ['CLOSED', 'a snapshot that had not landed yet', 'NONE'],
    ['ERROR', 'a snapshot that had not landed yet', 'NONE'],
    ['CLOSED', 'a snapshot whose only row was still preparing', 'PREPARING'],
    ['ERROR', 'a snapshot whose only row was still preparing', 'PREPARING'],
  ] as const)(
    'a read in flight when the socket went %s cannot light up %s',
    async (state, _label, before) => {
      const server = authority();
      const held = deferred<void>();
      const running = async () => ok(snapshot([entry(SECTION, { running: true })]));
      const inFlight = async () => {
        await held.promise;
        return running();
      };
      if (before === 'PREPARING') {
        server.queue(async () => ok(snapshot([entry(SECTION)])), inFlight, running);
      } else {
        server.queue(inFlight, running);
      }
      const view = desk(server.fetchImplementation);
      if (before === 'PREPARING') {
        await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('PREPARING'));
        act(() => { void view.value().refreshIntent(); });
      }
      await waitFor(() => expect(server.reads()).toHaveLength(before === 'PREPARING' ? 2 : 1));

      await act(async () => { view.watch.setState(state); });
      // The answer to the read that was already in flight arrives AFTER the
      // close, and says the server had it running.
      await act(async () => {
        held.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING');
      expect(view.value().active).toHaveLength(0);
      expect(view.value().isActive(SECTION)).toBe(false);
      expect(within(deskRow(SECTION)).queryByText('Watching')).toBeNull();

      // Only a read this page asked for after the socket came back may lift
      // it -- and then the page says what is really running again.
      await act(async () => { view.watch.setState('OPEN'); });
      await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));
      expect(view.value().active).toHaveLength(1);
    },
  );

  /**
   * A write is not evidence about the connection.
   *
   * The cutoff is measured from the moment the socket reached OPEN, so a PUT
   * sent after that point is "new enough" by sequence alone. It is still the
   * wrong KIND of answer: it says what the authority now holds, not that this
   * page can hear the watch it describes. The window is real -- the socket
   * opens, the user presses a button, and the read the reconnect asks for has
   * not been queued yet -- so it is entered here exactly as the page does,
   * inside one turn, before any effect has run.
   */
  it('does not let a write made after the socket reopened lift the cutoff', async () => {
    const server = authority();
    const held = deferred<void>();
    const running = (revision = 1) => snapshot([entry(SECTION, {
      revision,
      epoch: revision,
      running: true,
    })]);
    server.queue(
      async () => ok(running()),
      async (call) => {
        // The write answers immediately; the reconnect's own read is held, so
        // the page has nothing but the write to go on.
        if (call.method === 'PUT') return ok(committed(running(2), 2));
        await held.promise;
        return ok(running(2));
      },
    );
    const view = desk(server.fetchImplementation);
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));

    await act(async () => { view.watch.setState('CLOSED'); });
    expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING');

    await act(async () => {
      view.watch.setState('OPEN');
      // Same turn: the reconnect effect has not run, so this write is the
      // first operation issued on the new connection.
      void view.value().setSectionIntent(SECTION, POLICY);
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(server.writes()).toHaveLength(1));
    await waitFor(() => expect(server.reads()).toHaveLength(2));

    // The write came back COMMITTED, with a snapshot the server says is
    // running, and it was issued after the socket reopened. The page still
    // may not claim to be watching: no read has confirmed this connection.
    expect(view.value().intentStateFor(SECTION)).not.toBe('WATCHING');
    expect(view.value().active).toHaveLength(0);
    expect(view.value().isActive(SECTION)).toBe(false);
    expect(within(deskRow(SECTION)).queryByText('Watching')).toBeNull();

    // The read issued after OPEN is the evidence that lifts it.
    await act(async () => {
      held.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('WATCHING'));
    expect(view.value().active).toHaveLength(1);
    expect(server.writes()).toHaveLength(1);
  });
});

describe('the search entry says exactly what the desk says', () => {
  function selectionFixture() {
    return within(screen.getByLabelText('Section selection fixtures'));
  }

  it.each([
    [
      'a complete four-part stamp match',
      () => ok(snapshot([entry(SECTION, { running: true })])),
      'Watching',
    ],
    [
      'intent with nothing materialized',
      () => ok(snapshot([entry(SECTION)])),
      'Preparing',
    ],
    [
      'a watch running under a stamp the intent has moved past',
      () => ok(snapshot([{ ...entry(SECTION, { running: true }), revision: 5 }])),
      'Preparing',
    ],
    [
      'a watch running under a policy the user did not ask for',
      () => ok(snapshot([{
        ...entry(SECTION, { running: true }),
        policy: { ...POLICY, maxAudible: 9 },
      }])),
      'Preparing',
    ],
    [
      'a permanent failure',
      () => ok(snapshot([{
        ...entry(SECTION),
        failure: { classification: 'PERMANENT', reason: 'SECTION_NOT_FOUND', retryScheduled: false },
      }])),
      'Cannot watch · needs your decision',
    ],
    [
      'a teardown still running',
      () => ok(snapshot([entry(SECTION, { policy: null, pendingDisarm: true })])),
      'Stopping',
    ],
    [
      'a teardown still running under intent the user has restored',
      () => ok(snapshot([entry(SECTION, { pendingDisarm: true })])),
      'Preparing',
    ],
    [
      'no intent at all',
      () => ok(snapshot([])),
      'Add to watch list',
    ],
  ])('says %s', async (_label, response, expected) => {
    const server = authority();
    server.queue(async () => response());
    const view = desk(server.fetchImplementation, { selected: [], sections: [SECTION] });
    await waitFor(() => expect(view.value().intentStatus).toBe('READY'));
    if (expected === 'Add to watch list') expect(selectionFixture().getByRole('button', { name: 'Add to watch Section 00001' })).toBeTruthy();
    else expect(selectionFixture().getByText(expected, { selector: '.watch-workspace__badge' })).toBeTruthy();
  });

  it('says the state is unreadable rather than guessing at it', async () => {
    const server = authority();
    server.queue(async () => new Response('nope', { status: 500 }));
    const view = desk(server.fetchImplementation, { selected: [], sections: [SECTION] });
    await waitFor(() => expect(view.value().intentStatus).toBe('FAILED'));
    expect(selectionFixture().getByText('Watch state unreadable')).toBeTruthy();
  });

  it('says the state is still being read rather than guessing at it', async () => {
    const server = authority();
    const held = deferred<void>();
    server.queue(async () => {
      await held.promise;
      return ok(snapshot([entry(SECTION, { running: true })]));
    });
    desk(server.fetchImplementation, { selected: [], sections: [SECTION] });
    await waitFor(() => expect(selectionFixture().getByText('Reading watch state…')).toBeTruthy());
    held.resolve();
  });
});
describe('the mutation answer is decoded as strictly as the read', () => {
  function port(response: () => Response) {
    return createLocalDesiredWatchApi({
      fetch: (async () => response()) as unknown as typeof fetch,
      session: () => '00000000-0000-4000-8000-00000000f00d',
    });
  }

  const state = snapshot([entry(SECTION, { policy: null, revision: 2, epoch: 2 })]);

  it.each([
    [
      'an outcome nothing knows',
      () => ok({ ...committed(state), outcome: 'RETIRED' }),
    ],
    [
      'a committed answer on a refusal status',
      () => ok(committed(state), 409),
    ],
    [
      'a refusal on a success status',
      () => ok({
        contractVersion: 1,
        outcome: 'STALE_REVISION',
        replayed: false,
        authorityGeneration: 1,
        currentRevision: 9,
        maximum: null,
        committed: null,
        state: null,
      }),
    ],
    [
      'a commit with no state to show',
      () => ok({ ...committed(state), state: null }),
    ],
    [
      'a commit that does not say what it wrote',
      () => ok({ ...committed(state), committed: null }),
    ],
    [
      'a negative maximum',
      () => ok({
        contractVersion: 1,
        outcome: 'LIMIT_EXCEEDED',
        replayed: false,
        authorityGeneration: 1,
        currentRevision: null,
        maximum: -1,
        committed: null,
        state: null,
      }, 409),
    ],
    [
      'a field nobody agreed to',
      () => ok({ ...committed(state), future: true }),
    ],
    [
      'a refusal carrying a state it must not have',
      () => ok({
        contractVersion: 1,
        outcome: 'AUTHORITY_FULL',
        replayed: false,
        authorityGeneration: 1,
        currentRevision: null,
        maximum: 2048,
        committed: null,
        state,
      }, 503),
    ],
    [
      'an envelope carrying a field nobody agreed to',
      () => new Response(
        JSON.stringify({ protocolVersion: 1, data: committed(state), meta: {} }),
        { headers: { 'content-type': 'application/json' }, status: 200 },
      ),
    ],
    [
      'an envelope with no data at all',
      () => new Response(
        JSON.stringify({ protocolVersion: 1 }),
        { headers: { 'content-type': 'application/json' }, status: 200 },
      ),
    ],
    [
      'a commit carrying a currentRevision only a refusal has',
      () => ok({ ...committed(state), currentRevision: 1 }),
    ],
    [
      'a commit carrying a maximum only a refusal has',
      () => ok({ ...committed(state), maximum: 9 }),
    ],
    [
      'a stale revision that does not say which revision',
      () => ok({
        contractVersion: 1,
        outcome: 'STALE_REVISION',
        replayed: false,
        authorityGeneration: 1,
        currentRevision: null,
        maximum: null,
        committed: null,
        state: null,
      }, 409),
    ],
    [
      'a stale generation carrying a revision it cannot have meant',
      () => ok({
        contractVersion: 1,
        outcome: 'STALE_GENERATION',
        replayed: false,
        authorityGeneration: 2,
        currentRevision: 7,
        maximum: null,
        committed: null,
        state: null,
      }, 409),
    ],
    [
      'a capacity refusal that does not say what the cap is',
      () => ok({
        contractVersion: 1,
        outcome: 'LIMIT_EXCEEDED',
        replayed: false,
        authorityGeneration: 1,
        currentRevision: null,
        maximum: null,
        committed: null,
        state: null,
      }, 409),
    ],
    [
      'a mutation id conflict carrying a cap it has nothing to do with',
      () => ok({
        contractVersion: 1,
        outcome: 'MUTATION_ID_CONFLICT',
        replayed: false,
        authorityGeneration: 1,
        currentRevision: null,
        maximum: 9,
        committed: null,
        state: null,
      }, 409),
    ],
    [
      'a commit whose generation is not the generation of the state it returned',
      () => ok({ ...committed(state), authorityGeneration: 2 }),
    ],
    [
      'a commit whose revision no row in its own state holds',
      () => ok({
        ...committed(state),
        committed: { revision: 3, materializationEpoch: 2, epochChanged: true },
      }),
    ],
    [
      'a commit whose epoch no row in its own state holds',
      () => ok({
        ...committed(state),
        committed: { revision: 2, materializationEpoch: 3, epochChanged: true },
      }),
    ],
    [
      'a commit whose state says nothing about the Section it wrote',
      () => ok(committed(snapshot([entry(OTHER, { revision: 2, epoch: 2 })]))),
    ],
    [
      'a commit whose policy has no positive JavaScript-safe audible limit',
      () => ok(committed(snapshot([entry(SECTION, {
        policy: { ...POLICY, maxAudible: 0 },
        revision: 2,
        epoch: 2,
      })]))),
    ],
    [
      'a commit whose finite duration exceeds the JavaScript-safe wire domain',
      () => ok(committed(snapshot([entry(SECTION, {
        policy: {
          ...POLICY,
          continuousDuration: { kind: 'FINITE', seconds: 9_007_199_254_740_992 },
        },
        revision: 2,
        epoch: 2,
      })]))),
    ],
    [
      'a commit whose row is gone but which reports the numbers it used to hold',
      () => ok(committed(snapshot([entry(OTHER, { revision: 1, epoch: 1 })]), 2)),
    ],
    [
      'a commit whose row is gone and which reports half of the absent shape',
      () => ok({
        ...committed(snapshot([]), 0),
        committed: { revision: 0, materializationEpoch: 4, epochChanged: true },
      }),
    ],
  ])('refuses %s', async (_label, response) => {
    await expect(port(response).submit(
      { section: SECTION, policy: null },
      snapshot([entry(SECTION)]) as never,
    )).rejects.toThrow();
  });

  it('accepts the answers the authority really gives', async () => {
    const commit = await port(() => ok(committed(state))).submit(
      { section: SECTION, policy: null },
      snapshot([entry(SECTION)]) as never,
    );
    expect(commit.outcome).toBe('COMMITTED');
    expect(commit.snapshot?.entries[0]?.policy).toBeNull();

    const full = await port(() => ok({
      contractVersion: 1,
      outcome: 'AUTHORITY_FULL',
      replayed: false,
      authorityGeneration: 1,
      currentRevision: null,
      maximum: 2048,
      committed: null,
      state: null,
    }, 503)).submit(
      { section: SECTION, policy: null },
      snapshot([entry(SECTION)]) as never,
    );
    expect(full.outcome).toBe('UNAVAILABLE');
    expect(full.maximum).toBe(2048);
    expect(full.snapshot).toBeNull();
  });

  /**
   * A STOP whose own receipt crosses the rotation threshold writes a
   * tombstone and then rotates it away inside the same call, so the state it
   * ships genuinely has no row for the Section it just wrote. That is a
   * legitimate answer, and this is the exact body the local authority
   * produces for it -- `crates/bcsp-local-runtime/tests/desired_watch.rs`
   * pins the same shape from the other side.
   */
  it('accepts a commit whose row was legitimately collected by a rotation', async () => {
    const result = await port(() => ok({
      contractVersion: 1,
      outcome: 'COMMITTED',
      replayed: false,
      authorityGeneration: 2,
      currentRevision: null,
      maximum: null,
      committed: { revision: 0, materializationEpoch: 0, epochChanged: true },
      state: { contractVersion: 1, authorityGeneration: 2, entries: [] },
    })).submit(
      { section: SECTION, policy: null },
      snapshot([entry(SECTION)]) as never,
    );
    expect(result.outcome).toBe('COMMITTED');
    expect(result.snapshot?.generation).toBe(2);
    expect(result.snapshot?.entries).toEqual([]);
  });

  it('rejects a batch commit that does not account for every submitted Section', async () => {
    const state = snapshot([
      entry(SECTION, { revision: 2, epoch: 2 }),
      entry(OTHER, { revision: 3, epoch: 3 }),
    ]);
    await expect(port(() => ok({
      contractVersion: 1,
      outcome: 'COMMITTED',
      replayed: false,
      authorityGeneration: 1,
      currentRevision: null,
      maximum: null,
      committed: [{
        section: SECTION,
        revision: 2,
        materializationEpoch: 2,
        epochChanged: true,
      }],
      state,
    })).submitBatch?.([
      { section: SECTION, policy: POLICY },
      { section: OTHER, policy: POLICY },
    ], snapshot([entry(SECTION), entry(OTHER)]) as never)).rejects.toThrow();
  });
});

it.each([true, false])('keeps a stop with a remaining server row out of batch start (pendingDisarm=%s)', async (pendingDisarm) => {
  const server = authority();
  const stopping = entry(SECTION, { policy: null, running: true, pendingDisarm, revision: 5 });
  const stopped = entry(SECTION, { policy: null, revision: 6, epoch: 6 });
  server.queue(async () => ok(snapshot([stopping])), async () => ok(snapshot([stopping])), async () => ok(committed(snapshot([stopped]), 6)));
  const view = desk(server.fetchImplementation);
  await waitFor(() => expect(view.value().intentStateFor(SECTION)).toBe('STOPPING'));
  expect(screen.getByRole('button', { name: 'Start selected · 0' }).hasAttribute('disabled')).toBe(true);
  await act(async () => { await view.value().startSelected(POLICY); });
  expect(server.writes()).toHaveLength(0);
  const row = within(deskRow(SECTION));
  expect(row.getByRole('button', { name: 'Remove' }).hasAttribute('disabled')).toBe(true);
  await act(async () => row.getByRole('button', { name: 'Refresh watch state' }).click());
  expect(server.reads()).toHaveLength(2);
  await act(async () => row.getByRole('button', { name: 'Retry stop' }).click());
  expect(server.writes()[0]?.body).toMatchObject({ payload: { section: SECTION, policy: null, basedOnRevision: 5, authorityGeneration: 1 } });
  await waitFor(() => expect(row.getByRole('button', { name: 'Remove' }).hasAttribute('disabled')).toBe(false));
});

it('translates the service reason on an affected row', async () => {
  const server = authority();
  server.queue(async () => ok(snapshot([{ ...entry(SECTION), failure: { classification: 'PERMANENT', reason: 'TERM_OUT_OF_RANGE', retryScheduled: false } }])));
  const view = desk(server.fetchImplementation);
  await waitFor(() => expect(view.value().intentStatus).toBe('READY'));
  const row = deskRow(SECTION);
  expect(row.textContent).toContain('three-term watch range (the current term and the next two terms)');
  expect(row.textContent).not.toContain('TERM_OUT_OF_RANGE');
});
