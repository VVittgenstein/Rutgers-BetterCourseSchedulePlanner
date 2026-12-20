import type { IntentText } from './intentLabels';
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

import type {
  ActiveWatchId,
  OpenBatchStatusV1,
  OpenEpisodeV1,
  OpenFreshnessV1,
  OpenObservationV1,
  OpenRefreshStatusV1,
  OpenSectionStatusV1,
  ProductRuntimePort,
  SectionKey,
  TermCampusKey,
  WatchAlertV1,
  WatchAudioCueV1,
  WatchClientCommandV1,
  WatchConnectionState,
  WatchPolicyV1,
  WatchRecoveryState,
  WatchServerEventV1,
  WatchStartItemV1,
  WsServerEnvelope,
} from '../product';
import { ProductClientError } from '../product';
import {
  WatchAudioController,
  type WatchAudioUnlockResult,
} from './audio';
import {
  createBrowserNotificationPort,
  WATCH_RECOVERY_NOTIFICATION_GRACE_MILLISECONDS,
  WatchNotificationLedger,
  type WatchNotificationPermission,
  type WatchNotificationPort,
  type WatchNotificationRequest,
} from './notification';
import {
  evaluateWatchReadiness,
  isWatchContactFresh,
  nextReadinessExpiry,
  type WatchReadinessState,
} from './readiness';

import {
  canStartIntent,
  findIntentEntry,
  samePolicy,
  watchIntentState,
  type WatchIntentPort,
  type WatchIntentSnapshot,
  type WatchIntentState,
  type WatchIntentStatus,
} from './intent';

export type WatchAudioState = WatchAudioUnlockResult | 'MUTED' | 'UNLOCKING';

/** One submission inside a batch gesture. `policy === null` asks it to stop. */
export interface WatchIntentBatchItem {
  readonly sectionKey: SectionKey;
  readonly policy: WatchPolicyV1 | null;
}

/** Shared/public default. The local composition explicitly injects 255. */
export const MAX_SELECTED_SECTIONS = 9;
export const MAX_CONFIGURABLE_SELECTED_SECTIONS = 255;
/** A rapid add/remove gesture settles before telemetry touches the server. */
export const SELECTION_TELEMETRY_DEBOUNCE_MILLISECONDS = 300;
export const DEFAULT_WATCH_POLICY: WatchPolicyV1 = {
  notificationMode: 'ONE_SHOT',
  maxAudible: 3,
  continuousDuration: { kind: 'FINITE', seconds: 600 },
};

export interface ActiveWatchView {
  readonly activeWatchId: ActiveWatchId;
  readonly sectionKey: SectionKey;
  /**
   * `null` when this view was derived from the server's standing intent
   * rather than from the START frame that created the watch.
   *
   * A page that joins after a watch has started never receives that frame,
   * and the authority read does not carry a start time -- so the honest
   * answer is "this is running and here is how to address it", not a
   * timestamp invented to fill the field.
   */
  readonly startedAt: string | null;
  readonly policy: WatchPolicyV1;
}

export type WatchTelemetryResourceKind = 'SECTION' | 'BATCH';
export type WatchTelemetryResourceAvailability = 'CURRENT' | 'LKG' | 'ERROR_NO_DATA';

export interface WatchTelemetryResourceError {
  readonly httpStatus: number | null;
  readonly apiCode: string | null;
  readonly traceId: string | null;
  /**
   * Whether repeating the identical request could plausibly succeed.
   *
   * A transport failure, a 5xx, a timeout or a rate limit is the server (or
   * the network) having a bad moment; the same request later is a fair
   * question. A 400/404/422 is the server refusing the request AS WRITTEN --
   * a contract mismatch between this client and that server -- and asking
   * again on a timer only fills the log with the same refusal.
   */
  readonly retryable: boolean;
}

/** Per-resource REST evidence. WebSocket and audio state are intentionally independent. */
export interface WatchTelemetryResourceState {
  readonly key: string;
  readonly kind: WatchTelemetryResourceKind;
  readonly sectionKey: SectionKey | null;
  readonly batch: TermCampusKey | null;
  readonly availability: WatchTelemetryResourceAvailability;
  readonly loading: boolean;
  readonly lastSuccessAt: string | null;
  readonly error: WatchTelemetryResourceError | null;
}

export type WatchNoticeCode =
  | 'SELECTION_LIMIT'
  | 'SELECTION_SAVE_FAILED'
  | 'TERM_OUT_OF_RANGE'
  | 'START_REJECTED'
  | 'COMMAND_FAILED'
  | 'CONNECTION_LOST'
  | 'WATCH_STOPPED'
  | 'AUDIO_BLOCKED'
  | 'AUDIO_FAILED'
  | 'AUDIO_CAP_REACHED'
  | 'AUDIO_CUE_QUEUED'
  | 'WATCH_ALERT_OPEN'
  /** A selection could not be removed, because doing so would hide a watch. */
  | 'SELECTION_BLOCKED';

export interface WatchNotice {
  readonly maximum?: number | undefined;
  readonly audible?: { readonly count: number; readonly limit: number } | undefined;
  readonly id: number;
  readonly code: WatchNoticeCode;
  readonly tone: 'STATUS' | 'ALERT';
  readonly sectionKey?: SectionKey | undefined;
  readonly detail?: string | undefined;
}

export interface LiveWatchValue {
  readonly intentText?: IntentText | undefined;
  readonly selected: readonly SectionKey[];
  readonly maximumSelectedSections: number;
  readonly pending: readonly SectionKey[];
  readonly active: readonly ActiveWatchView[];
  readonly observations: readonly OpenObservationV1[];
  readonly episodes: readonly OpenEpisodeV1[];
  readonly alerts: readonly WatchAlertV1[];
  readonly notices: readonly WatchNotice[];
  readonly connection: WatchConnectionState;
  /**
   * What the transport is doing about a connection it lost.
   *
   * Separate from `connection` because they answer different questions: one
   * is the socket's state right now, the other is whether anything is going
   * to be done about it and when. A page that is waiting out a backoff and a
   * page whose user pressed Disconnect are both `CLOSED`, and telling the
   * user the same thing about both would be a lie to one of them.
   */
  readonly recovery: WatchRecoveryState;
  /** The five-ring truth chain. The only thing entitled to say "ready". */
  readonly readiness: WatchReadinessState;
  /** Page-level notifications this page decided are warranted, in order. */
  readonly notifications: readonly WatchNotificationRequest[];
  readonly notificationPermission: WatchNotificationPermission;
  readonly notificationsEnabled: boolean;
  /** The browser seam, so whatever renders a notification uses this one. */
  readonly notificationPort: WatchNotificationPort;
  readonly audioState: WatchAudioState;
  readonly muted: boolean;
  readonly volume: number;
  readonly continuousEpisodeIds: readonly string[];
  readonly batchStatuses: readonly OpenRefreshStatusV1[];
  readonly sectionStatuses: readonly OpenSectionStatusV1[];
  readonly telemetryResources: readonly WatchTelemetryResourceState[];
  readonly telemetryLoading: boolean;
  readonly starting: boolean;
  /**
   * The server's standing watch intent, when this target keeps any.
   *
   * `DISABLED` says the target has no durable intent at all, which is a
   * different statement from "there is none right now" -- the Public build
   * genuinely cannot have any. `FAILED` says the page could not read it, and
   * the workspace must then show that rather than the last good answer: a
   * green light left over from a successful read minutes ago is exactly the
   * comfortable lie this surface exists to avoid.
   */
  readonly intentStatus: WatchIntentStatus;
  readonly intent: WatchIntentSnapshot | null;
  /**
   * The Sections the last TRUSTED read said the server holds intent for.
   *
   * Identity only, and deliberately kept when a read fails. It is what stops
   * a failed read from taking a Section the user never selected off the desk
   * entirely -- which would remove the only STOP control for a watch that may
   * still be running. Nothing about it is a claim that anything is running:
   * while `intentStatus` is not `READY` the row shows as unavailable and
   * nothing on it may be submitted.
   */
  readonly intentSaved: readonly SectionKey[];
  intentStateFor(sectionKey: SectionKey): WatchIntentState | null;
  /**
   * Asks the server to watch a section with `policy`, or to stop watching it
   * with `null`.
   *
   * Addressed by SECTION rather than by a running watch id, because the
   * intent exists whether or not anything is running for it -- a section the
   * runtime cannot arm today must still be stoppable.
   *
   * A no-op returning `false` on a target without durable intent.
   */
  setSectionIntent(sectionKey: SectionKey, policy: WatchPolicyV1 | null): Promise<boolean>;
  /**
   * Runs one BATCH gesture -- one press of Start selected, one press of Apply
   * policy -- against a single immutable basis.
   *
   * `plan` is handed the snapshot captured when the user pressed, and every
   * submission the batch makes is compared against that one: the generation
   * it was showing, and each Section's own revision from it. Capturing per
   * item instead is what turns a batch into a silent overwrite -- the second
   * item picks up whatever the first item's answer returned, so a change
   * another tab made to it, or a rotation the first item triggered, is
   * applied over rather than refused. A refusal ends the batch; nothing is
   * ever resubmitted.
   */
  setSectionIntentBatch(
    plan: (basis: WatchIntentSnapshot) => readonly WatchIntentBatchItem[],
  ): Promise<void>;
  refreshIntent(): Promise<void>;
  isSelected(sectionKey: SectionKey): boolean;
  isActive(sectionKey: SectionKey): boolean;
  /**
   * Whether this section may be taken off the managed list right now.
   *
   * `false` while the server still wants it, while its teardown is still
   * running, and -- fail closed -- whenever the standing intent could not be
   * read at all. This list is the only place a watch can be stopped from, so
   * removing a row from it while something is still watching leaves a watch
   * that keeps polling and keeps ringing with nothing left to press.
   */
  isRemovable(sectionKey: SectionKey): boolean;
  isWatchable(sectionKey: SectionKey): boolean;
  updateWatchableTerms(terms: readonly string[]): void;
  select(sectionKey: SectionKey): void;
  remove(sectionKey: SectionKey): void;
  startSelected(policy: WatchPolicyV1): Promise<void>;
  stop(watch: ActiveWatchView): void;
  updatePolicy(watch: ActiveWatchView, policy: WatchPolicyV1): void;
  acknowledge(episode: OpenEpisodeV1): void;
  acknowledgeAll(): void;
  resume(episode: OpenEpisodeV1): void;
  resetAudibleCount(watch: ActiveWatchView): void;
  dismissAlert(alert: WatchAlertV1): void;
  dismissNotice(id: number): void;
  disconnect(): void;
  /**
   * Re-establishes the connection after the user stopped it.
   *
   * The same product control as before -- there is no separate Resume
   * feature. It exists as its own callback only because a Disconnect is a
   * hard barrier: nothing but an explicit ask lifts it, so the ask has to be
   * expressible.
   */
  reconnect(): void;
  /** Hands one decided notification to whatever renders it, then forgets it. */
  consumeNotification(id: number): WatchNotificationRequest | null;
  setNotificationsEnabled(enabled: boolean): void;
  requestNotificationPermission(): void;
  enableSound(): Promise<WatchAudioUnlockResult>;
  testSound(): Promise<WatchAudioUnlockResult>;
  setMuted(muted: boolean): void;
  setVolume(volume: number): void;
  refreshTelemetry(): Promise<void>;
  retryTelemetryResource(key: string): Promise<void>;
}

/**
 * What kind of question an authority answer is the answer to.
 *
 * `READ` is this page asking the server what is running, right now, over the
 * connection it holds. `MUTATION` is the server reporting what one write
 * left behind. The page applies both -- they carry the same snapshot shape,
 * and either can settle a Section whose outcome was unknown -- but only a
 * `READ` is evidence about the CONNECTION, and the socket-wide cutoff is
 * lifted by nothing else.
 */
type WatchAuthorityEvidence = 'READ' | 'MUTATION';

const LiveWatchContext = createContext<LiveWatchValue | null>(null);

function sectionIdentity(sectionKey: SectionKey): string {
  return `${sectionKey.term}\u0000${sectionKey.campus}\u0000${sectionKey.index}`;
}

function sameSection(left: SectionKey, right: SectionKey): boolean {
  return sectionIdentity(left) === sectionIdentity(right);
}

function sameSelection(left: readonly SectionKey[], right: readonly SectionKey[]): boolean {
  return left.length === right.length
    && left.every((section, index) => sameSection(section, right[index]!));
}

function normalizeSelectionLimit(value: number): number {
  if (!Number.isFinite(value)) return MAX_SELECTED_SECTIONS;
  return Math.min(MAX_CONFIGURABLE_SELECTED_SECTIONS, Math.max(1, Math.trunc(value)));
}

/**
 * The one place a `{term, campus}` batch key is minted.
 *
 * `SectionKey extends TermCampusKey`, so a Section key passes anywhere a
 * batch key is wanted -- and its `index` then goes on the wire with it. The
 * server's batch key is strict (`deny_unknown_fields`) and answers 400 to
 * the extra field. Every batch request and every stored batch identity goes
 * through here so nothing but the two fields survives, whatever was handed in.
 */
function batchOf(key: TermCampusKey): TermCampusKey {
  return { term: key.term, campus: key.campus };
}

function sameBatch(left: TermCampusKey, right: TermCampusKey): boolean {
  return left.term === right.term && left.campus === right.campus;
}

function batchIdentity(batch: TermCampusKey): string {
  return `${batch.term}\u0000${batch.campus}`;
}

function sectionTelemetryFailureKey(sectionKey: SectionKey): string {
  return `section:${sectionIdentity(sectionKey)}`;
}

function batchTelemetryFailureKey(batch: TermCampusKey): string {
  return `batch:${batchIdentity(batch)}`;
}

/**
 * How long a burst of observations for one batch is allowed to settle before
 * the page asks for that batch's status once.
 *
 * The server emits one OPEN_OBSERVATION per watched Section as it walks a
 * refresh, so nine Sections in one batch arrive as nine frames within a
 * fraction of a second. Each status read costs the server most of a second
 * under a shared lock; nine of them for one answer is eight too many.
 */
export const BATCH_STATUS_COALESCE_MILLISECONDS = 250;

function sectionTelemetryTarget(sectionKey: SectionKey): WatchTelemetryResourceState {
  return {
    key: sectionTelemetryFailureKey(sectionKey),
    kind: 'SECTION',
    sectionKey,
    batch: null,
    availability: 'ERROR_NO_DATA',
    loading: false,
    lastSuccessAt: null,
    error: null,
  };
}

function batchTelemetryTarget(batch: TermCampusKey): WatchTelemetryResourceState {
  return {
    key: batchTelemetryFailureKey(batch),
    kind: 'BATCH',
    sectionKey: null,
    batch: batchOf(batch),
    availability: 'ERROR_NO_DATA',
    loading: false,
    lastSuccessAt: null,
    error: null,
  };
}

/**
 * What this page knows about the reads it has issued for one resource.
 *
 * `issued` is the revision of the newest read -- or of a WebSocket answer
 * that outranks any read still out; `settled` is the revision of the newest
 * answer already put on the resource; `inFlight` counts reads not yet
 * answered, from every path that issues them. Revisions only grow, so two
 * reads for one resource can always be ordered, whichever path issued them
 * and however they overlap -- and `loading` can be derived from the count
 * instead of being flipped by whichever read happens to finish last.
 */
interface TelemetryReadLedger {
  issued: number;
  settled: number;
  inFlight: number;
}

interface TelemetryReadOutcome {
  /** Another read for this resource is still out. */
  readonly loading: boolean;
  /** No newer answer is on the resource yet, so this one may go on it. */
  readonly ordered: boolean;
  /** This is the newest read issued, so its status may replace the content. */
  readonly newest: boolean;
}

type TelemetryReadLedgers = Map<string, TelemetryReadLedger>;

function beginTelemetryRead(ledgers: TelemetryReadLedgers, key: string): number {
  const ledger = ledgers.get(key) ?? { issued: 0, settled: 0, inFlight: 0 };
  ledger.issued += 1;
  ledger.inFlight += 1;
  ledgers.set(key, ledger);
  return ledger.issued;
}

/** Books the end of one read. Applying its answer is the caller's decision. */
function settleTelemetryRead(
  ledgers: TelemetryReadLedgers,
  key: string,
  revision: number,
): TelemetryReadOutcome {
  const ledger = ledgers.get(key) ?? { issued: revision, settled: 0, inFlight: 1 };
  ledger.inFlight = Math.max(0, ledger.inFlight - 1);
  ledgers.set(key, ledger);
  return {
    loading: ledger.inFlight > 0,
    ordered: revision > ledger.settled,
    newest: revision === ledger.issued,
  };
}

function recordTelemetryAnswer(ledgers: TelemetryReadLedgers, key: string, revision: number): void {
  const ledger = ledgers.get(key);
  if (ledger !== undefined && revision > ledger.settled) ledger.settled = revision;
}

/**
 * Outranks every read still out for a resource, without issuing one.
 *
 * A WebSocket observation is newer than any REST answer that was asked for
 * before it arrived; the read still settles its resource when it lands, but
 * its status no longer replaces the content.
 */
function supersedeTelemetryReads(ledgers: TelemetryReadLedgers, key: string): void {
  const ledger = ledgers.get(key) ?? { issued: 0, settled: 0, inFlight: 0 };
  ledger.issued += 1;
  ledgers.set(key, ledger);
}

function telemetryReadInFlight(ledgers: TelemetryReadLedgers, key: string): boolean {
  return (ledgers.get(key)?.inFlight ?? 0) > 0;
}

type TelemetryAnswer<T> =
  | { readonly kind: 'ANSWERED'; readonly status: T }
  | { readonly kind: 'FAILED'; readonly error: unknown };

/** Runs one read to an answer or a failure; never throws, never hangs a ledger. */
async function readTelemetry<T>(
  read: () => Promise<T>,
  normalize: (status: T) => T,
): Promise<TelemetryAnswer<T>> {
  try {
    return { kind: 'ANSWERED', status: normalize(await read()) };
  } catch (error) {
    return { kind: 'FAILED', error };
  }
}

/**
 * Whether the same request, repeated, is a reasonable thing to send.
 *
 * Classified strictly by HTTP status: no status (the network, an abort, a
 * decode failure) and every 5xx are transient by nature, and so are a
 * timeout (408) and a rate limit (429). Any other 4xx is the server rejecting
 * the request as sent -- this client and that server disagree about the
 * contract -- and nothing about waiting changes that.
 */
function isRetryableTelemetryStatus(status: number | null): boolean {
  return status === null || status >= 500 || status === 408 || status === 429;
}

function telemetryError(error: unknown): WatchTelemetryResourceError {
  if (error instanceof ProductClientError) {
    return {
      httpStatus: error.status,
      apiCode: error.apiError?.error.code ?? null,
      traceId: error.apiError?.error.traceId ?? null,
      retryable: isRetryableTelemetryStatus(error.status),
    };
  }
  return { httpStatus: null, apiCode: null, traceId: null, retryable: true };
}

function sectionLastSuccessAt(status: OpenSectionStatusV1): string | null {
  return status.freshness.observedAt;
}

function batchLastSuccessAt(status: OpenRefreshStatusV1): string | null {
  return status.lastValidObservation?.observedAt
    ?? status.freshness.observedAt;
}

function expireFreshness(freshness: OpenFreshnessV1, now: number): OpenFreshnessV1 {
  if (freshness.state !== 'FRESH' || freshness.freshUntil === null) return freshness;
  const freshUntil = Date.parse(freshness.freshUntil);
  if (!Number.isFinite(freshUntil) || now <= freshUntil) return freshness;
  const observedAt = freshness.observedAt === null ? Number.NaN : Date.parse(freshness.observedAt);
  const elapsedSeconds = Number.isFinite(observedAt)
    ? Math.max(0, Math.floor((now - observedAt) / 1_000))
    : freshness.lastKnownGoodAgeSeconds;
  return {
    ...freshness,
    state: 'STALE',
    lastKnownGoodAgeSeconds: elapsedSeconds,
    uncertainty: 'STALE_LAST_KNOWN_GOOD',
  };
}

function normalizeSectionStatus(status: OpenSectionStatusV1, now = Date.now()): OpenSectionStatusV1 {
  return { ...status, freshness: expireFreshness(status.freshness, now) };
}

function normalizeBatchStatus(status: OpenRefreshStatusV1, now = Date.now()): OpenRefreshStatusV1 {
  return { ...status, freshness: expireFreshness(status.freshness, now) };
}

function normalizeOpenBatchStatus(status: OpenBatchStatusV1, now = Date.now()): OpenBatchStatusV1 {
  return {
    ...status,
    refresh: normalizeBatchStatus(status.refresh, now),
    sections: status.sections.map((section) => normalizeSectionStatus(section, now)),
  };
}

function futureFreshnessExpiry(freshness: OpenFreshnessV1, now: number): number | null {
  if (freshness.state !== 'FRESH' || freshness.freshUntil === null) return null;
  const expiry = Date.parse(freshness.freshUntil);
  return Number.isFinite(expiry) && expiry > now ? expiry : null;
}

const MAX_BROWSER_TIMEOUT_MILLISECONDS = 2_147_000_000;

function replaceByIdentity<T>(
  values: readonly T[],
  next: T,
  identity: (value: T) => string,
): readonly T[] {
  const key = identity(next);
  const index = values.findIndex((value) => identity(value) === key);
  if (index < 0) return [...values, next];
  return values.map((value, valueIndex) => valueIndex === index ? next : value);
}

function defaultPageVisibility(): boolean {
  // A host with no document cannot be hidden. Answering "hidden" there would
  // put every server-rendered or test environment into the fallback branch.
  if (typeof document === 'undefined') return true;
  return document.visibilityState !== 'hidden';
}

/**
 * The subject a failed cue belongs to.
 *
 * The same episode as the alert the user was already shown, when one can be
 * found: "it opened" and "you did not hear it" are one thing to tell someone,
 * not two. A cue with no matching alert falls back to its own identity, which
 * still deduplicates it against itself.
 */
function cueSubject(cue: WatchAudioCueV1, episodeByWatch: ReadonlyMap<string, string>): string {
  if (cue.trigger.kind === 'CONTINUOUS_EPISODE') return `episode:${cue.trigger.episodeId}`;
  const episodeId = episodeByWatch.get(cue.activeWatchId);
  return episodeId === undefined ? `cue:${cue.cueId}` : `episode:${episodeId}`;
}

export interface LiveWatchProviderProps {
  readonly intentText?: IntentText | undefined;
  readonly children: ReactNode;
  readonly runtime: ProductRuntimePort;
  readonly audio?: WatchAudioController | undefined;
  /**
   * Supplied by a target that keeps standing watch intent on the server.
   *
   * When it is present, starting and stopping a watch is a change to that
   * intent rather than a command on the socket, and the socket stops being
   * able to start or stop anything. Two sources of truth for "is this
   * watched" would disagree the first time one of them was used.
   */
  readonly intent?: WatchIntentPort | undefined;
  readonly initialSelected?: readonly SectionKey[] | undefined;
  /** Target-owned cap: shared/public defaults to 9; local injects 255. */
  readonly maximumSelectedSections?: number | undefined;
  readonly initialWatchableTerms?: readonly string[] | undefined;
  readonly initialVolume?: number | undefined;
  /**
   * The browser's notification seam.
   *
   * Injected rather than reached for so a test can drive permission states,
   * and so a host without the API is an ordinary `unsupported` answer instead
   * of a crash.
   */
  readonly notifications?: WatchNotificationPort | undefined;
  /** The in-app switch. A user who turns notifications off keeps them off. */
  readonly initialNotificationsEnabled?: boolean | undefined;
  readonly onNotificationsEnabledChange?: ((enabled: boolean) => void) | undefined;
  /** Reads the page's visibility. Injected for the same reason as the clock. */
  readonly pageVisibility?: (() => boolean) | undefined;
  readonly clock?: (() => number) | undefined;
  readonly onSelectedChange?: (
    (selected: readonly SectionKey[]) => void | Promise<void>
  ) | undefined;
  readonly onVolumeChange?: ((volume: number) => void) | undefined;
}

export function LiveWatchProvider({
  audio,
  children,
  clock,
  intent,
  intentText,
  initialSelected = [],
  initialWatchableTerms,
  initialVolume = 70,
  initialNotificationsEnabled = true,
  maximumSelectedSections = MAX_SELECTED_SECTIONS,
  notifications,
  onNotificationsEnabledChange,
  onSelectedChange,
  onVolumeChange,
  pageVisibility,
  runtime,
}: LiveWatchProviderProps) {
  const selectionLimit = normalizeSelectionLimit(maximumSelectedSections);
  const [audioController] = useState(() => audio ?? new WatchAudioController());
  const [notificationPort] = useState<WatchNotificationPort>(
    () => notifications ?? createBrowserNotificationPort(),
  );
  const now = useCallback(() => (clock ?? Date.now)(), [clock]);
  const readVisibility = useCallback(
    () => (pageVisibility ?? defaultPageVisibility)(),
    [pageVisibility],
  );
  const [selected, setSelected] = useState<readonly SectionKey[]>(() =>
    initialSelected.slice(0, selectionLimit));
  const [pending, setPending] = useState<readonly SectionKey[]>([]);
  const [active, setActive] = useState<readonly ActiveWatchView[]>([]);
  const [observations, setObservations] = useState<readonly OpenObservationV1[]>([]);
  const [episodes, setEpisodes] = useState<readonly OpenEpisodeV1[]>([]);
  const [alerts, setAlerts] = useState<readonly WatchAlertV1[]>([]);
  const [notices, setNotices] = useState<readonly WatchNotice[]>([]);
  const [connection, setConnection] = useState<WatchConnectionState>(runtime.watch.state);
  const [recovery, setRecovery] = useState<WatchRecoveryState>(() => runtime.watch.recovery);
  /**
   * When the server last proved it was there, as the page renders it.
   *
   * Held in state as well as read at evaluation time: the state is what makes
   * a new heartbeat re-render the readiness surface, and the read is what
   * makes an ABSENT heartbeat expire one. Neither alone is enough -- a hidden
   * tab's timers are throttled, so a page that only scheduled an expiry could
   * stay green for as long as the browser felt like sleeping it.
   */
  const [lastContactAt, setLastContactAt] = useState<number | null>(() => runtime.watch.lastContactAt);
  const [contactEvaluatedAt, setContactEvaluatedAt] = useState<number>(() => now());
  const [pageVisible, setPageVisible] = useState<boolean>(() => readVisibility());
  const [notificationPermission, setNotificationPermission] = useState<WatchNotificationPermission>(
    () => notificationPort.permission,
  );
  const [notificationsEnabled, setNotificationsEnabledState] = useState(initialNotificationsEnabled);
  const [notificationQueue, setNotificationQueue] = useState<readonly WatchNotificationRequest[]>([]);
  const [connectionPlanRevision, setConnectionPlanRevision] = useState(0);
  const [audioState, setAudioState] = useState<WatchAudioState>('MUTED');
  const [muted, setMutedState] = useState(true);
  const [volume, setVolumeState] = useState(() =>
    Math.min(100, Math.max(0, Number.isFinite(initialVolume) ? initialVolume : 70)));
  const [continuousEpisodeIds, setContinuousEpisodeIds] = useState<readonly string[]>([]);
  const [batchStatuses, setBatchStatuses] = useState<readonly OpenRefreshStatusV1[]>([]);
  const [sectionStatuses, setSectionStatuses] = useState<readonly OpenSectionStatusV1[]>([]);
  const [telemetryResources, setTelemetryResources] = useState<
    readonly WatchTelemetryResourceState[]
  >([]);
  const [telemetryLoading, setTelemetryLoading] = useState(false);
  const [starting, setStarting] = useState(false);
  const [intentSnapshot, setIntentSnapshot] = useState<WatchIntentSnapshot | null>(null);
  const [intentStatus, setIntentStatus] = useState<WatchIntentStatus>(
    intent === undefined ? 'DISABLED' : 'LOADING',
  );
  /**
   * Sections this page has direct physical evidence are no longer running.
   *
   * Kept apart from the snapshot rather than folded into it, because they are
   * different KINDS of statement and one has to be able to overrule the
   * other. The snapshot is the server's answer; this is what this page saw
   * happen since. A later answer clears it -- see `applyAuthority`.
   */
  const [disproved, setDisproved] = useState<ReadonlySet<string>>(() => new Set());
  /**
   * The Sections the last TRUSTED read said the server was managing.
   *
   * Kept across a failed read on purpose. A failed read means "this page can
   * no longer say what is running", not "the user never asked for anything":
   * dropping these takes the desk row -- and with it the only STOP control --
   * off the screen for exactly the sections the user did not put in their
   * selection. The row comes back as unavailable rather than green, and
   * nothing on it may be submitted until a read succeeds again.
   *
   * "Managing" is deliberately wider than "wants watched". A tombstone whose
   * teardown is still running, and a row the server still reports something
   * materialized for, both name a physical watch that may still be alive --
   * so a STOP fault followed by a failed read must not be able to hide one.
   */
  const [trustedIdentities, setTrustedIdentities] = useState<readonly SectionKey[]>([]);
  /**
   * Sections the last trusted authority answer said still named a physical
   * watch, including one whose teardown had not finished.
   *
   * Kept separately from `effectiveActive`: a socket cutoff correctly removes
   * every green light, but does not turn the Section that may still be
   * running into an irrelevant telemetry target. Unlike `trustedIdentities`,
   * this excludes merely desired/preparing rows, keeping the worst-case
   * telemetry union at 255 selected plus 255 physical watches.
   */
  const [trustedTelemetryIdentities, setTrustedTelemetryIdentities] = useState<
    readonly SectionKey[]
  >([]);
  /**
   * Sections with a mutation whose outcome this page does not know.
   *
   * A submission is sent and then anything can happen to the answer: the
   * response is lost, the body does not decode, the authority refuses and the
   * re-read hangs. In every one of those the server may or may not have acted
   * -- and the one thing the page must not do is go on offering the state it
   * held before as if nothing had been asked. So the Section loses its green
   * light, its Remove button and its right to submit again until an authority
   * answer issued no earlier than the mutation itself comes back.
   *
   * It is also an IDENTITY. A START whose response was lost may have armed a
   * watch the previous snapshot knows nothing about, and a row that is not on
   * the desk is a watch with no control at all.
   */
  const [uncertain, setUncertain] = useState<readonly SectionKey[]>([]);
  /**
   * True while this page cannot assert that ANY watch is running.
   *
   * The socket it was watching through closed. Section-by-section evidence
   * cannot express that: a read issued before the close can land after it,
   * carrying rows the server believed were running at the time, and if the
   * page had nothing running when the socket went -- a snapshot that was
   * still null, or every row still preparing -- there is no per-Section
   * evidence for that answer to lose against. It would simply light up. So
   * the close is recorded as a cutoff over ALL authority answers, and only a
   * successful read issued after the socket is open again can lift it.
   */
  const [socketCutoff, setSocketCutoff] = useState(false);
  const [watchableTerms, setWatchableTerms] = useState<ReadonlySet<string> | null>(() =>
    initialWatchableTerms === undefined ? null : new Set(initialWatchableTerms));
  /**
   * What is running, as the SERVER reports it.
   *
   * With durable intent this replaces the list built from START frames,
   * because that list is only ever as complete as this page's own history: a
   * page that joins after the watches were armed receives no START frame and
   * would show zero active watches -- an active count of 0, a connection line
   * that says nothing is being watched, no audio warning when sound is
   * blocked, and no way to reach the controls for an episode it can see. The
   * authority read is the same answer for every page, whenever it arrived.
   */
  /**
   * The authority read, with this page's own physical evidence applied.
   *
   * An authority snapshot is the server's answer as of when it was taken, and
   * a `WATCH_STOPPED` frame or a socket that closed is newer, first-hand
   * evidence that the answer is no longer true. Waiting for the next GET to
   * agree is exactly how a page keeps a green light lit for a watch it has
   * just been told ended -- and a GET can hang.
   *
   * Only the RUNNING half is disproved. Which sections the user wants watched
   * is not something a stopped watch says anything about, and the rows are
   * what carry the STOP control.
   */
  const uncertainKeys = useMemo(
    () => new Set(uncertain.map(sectionIdentity)),
    [uncertain],
  );
  const disprovedSnapshot = useMemo<WatchIntentSnapshot | null>(() => {
    if (intentSnapshot === null) return null;
    if (!socketCutoff && disproved.size === 0 && uncertainKeys.size === 0) return intentSnapshot;
    return {
      ...intentSnapshot,
      entries: intentSnapshot.entries.map((entry) => {
        if (entry.running === null) return entry;
        if (socketCutoff) return { ...entry, running: null };
        const identity = sectionIdentity(entry.section);
        return disproved.has(identity) || uncertainKeys.has(identity)
          ? { ...entry, running: null }
          : entry;
      }),
    };
  }, [disproved, intentSnapshot, socketCutoff, uncertainKeys]);
  /**
   * Every Section this page must keep a control for, whatever it can read.
   *
   * The union of what the last trusted read was managing and what this page
   * has an unsettled mutation for. The second half is not caution: a START
   * whose response was lost may already be watching, and the snapshot that
   * predates it says nothing about the Section at all.
   */
  const intentSaved = useMemo<readonly SectionKey[]>(() => {
    if (uncertain.length === 0) return trustedIdentities;
    const rows = [...trustedIdentities];
    const known = new Set(rows.map(sectionIdentity));
    for (const sectionKey of uncertain) {
      const identity = sectionIdentity(sectionKey);
      if (known.has(identity)) continue;
      known.add(identity);
      rows.push(sectionKey);
    }
    return rows;
  }, [trustedIdentities, uncertain]);
  const authorityTelemetryIdentities = useMemo<readonly SectionKey[]>(() =>
    trustedTelemetryIdentities.filter((section) => !disproved.has(sectionIdentity(section))),
  [disproved, trustedTelemetryIdentities]);
  const intentActive = useMemo<readonly ActiveWatchView[]>(() => {
    if (intent === undefined || disprovedSnapshot === null) return [];
    return disprovedSnapshot.entries.flatMap((entry) => entry.running === null ? [] : [{
      activeWatchId: entry.running.activeWatchId,
      sectionKey: entry.section,
      startedAt: null,
      policy: entry.running.policy,
    }]);
  }, [disprovedSnapshot, intent]);
  const effectiveActive = intent === undefined ? active : intentActive;
  const selectedRef = useRef(selected);
  /** Last selection the target's persistence callback confirmed. */
  const confirmedSelection = useRef(selected);
  /** Latest optimistic selection; intermediate drafts may be coalesced. */
  const desiredSelection = useRef(selected);
  const selectionPersistenceRunning = useRef(false);
  const onSelectedChangeRef = useRef(onSelectedChange);
  const activeRef = useRef(active);
  const authorityTelemetryRef = useRef(authorityTelemetryIdentities);
  const pendingRef = useRef(pending);
  const audioStateRef = useRef<WatchAudioState>(audioState);
  const mutedRef = useRef(muted);
  const volumeRef = useRef(volume);
  const telemetryResourcesRef = useRef(telemetryResources);
  const continuousEpisodeIdsRef = useRef(continuousEpisodeIds);
  const pendingPolicies = useRef(new Map<string, WatchPolicyV1>());
  const queuedStart = useRef<readonly WatchStartItemV1[] | null>(null);
  const noticeId = useRef(0);
  const telemetryAbort = useRef<AbortController | null>(null);
  const selectionTelemetryTimer = useRef<ReturnType<typeof globalThis.setTimeout> | null>(null);
  /**
   * The generation of the desk's telemetry. Bumped by a reset -- the last
   * Section leaving, a removal, unmount -- so a read that was out across one
   * cannot put anything back. A refresh pass is not a reset: it outranks the
   * reads before it by revision, and lets them settle their own rows.
   */
  const telemetryEpoch = useRef(0);
  const telemetryReads = useRef<TelemetryReadLedgers>(new Map());
  // Batch status reads are coalesced per batch identity: a burst of
  // observations settles into one read, and a batch with a read in flight
  // takes at most one follow-up rather than one more read per frame.
  const batchStatusTimers = useRef(new Map<string, ReturnType<typeof globalThis.setTimeout>>());
  const batchStatusFollowUps = useRef(new Set<string>());
  const hadConnection = useRef(runtime.watch.state === 'OPEN');
  const announcedAlerts = useRef(new Set<string>());
  const announcedAudioCaps = useRef(new Set<ActiveWatchId>());
  const audioProviderMounted = useRef(false);
  const startAttempt = useRef(0);
  const startingRef = useRef(false);
  const watchableTermsRef = useRef(watchableTerms);
  const intentSnapshotRef = useRef(intentSnapshot);
  const intentStatusRef = useRef(intentStatus);
  const intentConnection = useRef<WatchConnectionState | null>(null);
  // ONE ordered domain for every authority answer.
  //
  // A GET issued before a STOP can return after it. Applied as it arrived,
  // its full snapshot puts the section back to WATCHING -- the page shows a
  // green light for intent the user has already cancelled, and the tombstone
  // that proves they cancelled it is the thing that got overwritten. Two
  // writes to different sections have the same problem in the other
  // direction. So authority operations run one at a time, in the order they
  // were asked for, and an answer from an earlier operation can never be
  // applied over a later one's.
  const authorityQueue = useRef<Promise<unknown>>(Promise.resolve());
  const authorityIssued = useRef(0);
  const authorityApplied = useRef(0);
  /**
   * Each disproof, against the operation counter at the moment it arrived.
   *
   * A read that was already in flight when the watch stopped is not newer
   * information about it, however late it lands, so only an answer to an
   * operation issued AFTER the evidence may clear it.
   */
  const disprovedAt = useRef(new Map<string, number>());
  /**
   * Each unsettled mutation, against the operation counter it was sent under.
   *
   * Cleared by an authority answer from that operation or a later one, and by
   * nothing else: an answer to a read that was already in flight when the
   * mutation went out describes the world before it, so treating it as the
   * outcome would restore exactly the state the mutation may have replaced.
   */
  const uncertainAt = useRef(new Map<string, { readonly at: number; readonly section: SectionKey }>());
  /**
   * The operation counter at the moment the socket last reached OPEN, while a
   * cutoff stands.
   *
   * `null` means the cutoff cannot be lifted yet -- the socket is not open, so
   * no read that could lift it has been issued. Once it is a number, only an
   * answer to an operation issued AFTER it counts: a read that was in flight
   * across the close is not evidence about the connection that replaced it.
   */
  const cutoffReleaseAt = useRef<number | null>(null);
  const socketCutoffRef = useRef(false);
  /**
   * What THIS page asked to have watched, on a target with no durable intent.
   *
   * The re-arm plan, and deliberately not `selected`: a selection is a list
   * of Sections the user is looking at, and re-arming from it would start
   * watching things they never pressed Start on. Entries go in on an explicit
   * Start and come out on an explicit Stop or Remove, on a `WATCH_STOPPED`
   * frame, when the term leaves the watchable window, or on a term-range
   * rejection. Transient failures keep the entry for reconnect.
   */
  const connectionIntents = useRef(new Map<string, WatchStartItemV1>());
  /**
   * The episode a running watch last raised an alert for.
   *
   * Written synchronously as the alert is handled, because the cue that may
   * fail for it can arrive in the SAME burst -- the server writes both frames
   * into one dispatch. A copy refreshed by a passive effect is still empty
   * when the second frame is handled, and the page would tell the user about
   * one Section twice.
   */
  const alertEpisodeByWatch = useRef(new Map<string, string>());
  /**
   * Bumped whenever the plan is edited, so what the page RENDERS about it can
   * follow. The map itself stays a ref because the reconnect handler reads it
   * synchronously, in the same turn the socket opens.
   */
  const bumpConnectionPlan = useCallback(() => setConnectionPlanRevision((value) => value + 1), []);
  const notificationLedger = useRef(new WatchNotificationLedger());
  const notificationsEnabledRef = useRef(notificationsEnabled);
  const notificationPermissionRef = useRef(notificationPermission);
  const pageVisibleRef = useRef(pageVisible);
  const alertsRef = useRef(alerts);
  const recoveryRef = useRef(recovery);
  /** When the current outage began, or `null` while the page is connected. */
  const outageSince = useRef<number | null>(null);
  /** True once this outage has been announced, so a flap does not spam. */
  const outageAnnounced = useRef(false);

  useEffect(() => { intentSnapshotRef.current = intentSnapshot; }, [intentSnapshot]);
  useEffect(() => { intentStatusRef.current = intentStatus; }, [intentStatus]);
  useEffect(() => { selectedRef.current = selected; }, [selected]);
  useEffect(() => { onSelectedChangeRef.current = onSelectedChange; }, [onSelectedChange]);
  useEffect(() => { activeRef.current = effectiveActive; }, [effectiveActive]);
  useEffect(() => {
    authorityTelemetryRef.current = authorityTelemetryIdentities;
  }, [authorityTelemetryIdentities]);
  useEffect(() => { pendingRef.current = pending; }, [pending]);
  useEffect(() => { audioStateRef.current = audioState; }, [audioState]);
  useEffect(() => { mutedRef.current = muted; }, [muted]);
  useEffect(() => { volumeRef.current = volume; }, [volume]);
  useEffect(() => { telemetryResourcesRef.current = telemetryResources; }, [telemetryResources]);
  useEffect(() => { continuousEpisodeIdsRef.current = continuousEpisodeIds; }, [continuousEpisodeIds]);
  useEffect(() => { watchableTermsRef.current = watchableTerms; }, [watchableTerms]);
  useEffect(() => { notificationsEnabledRef.current = notificationsEnabled; }, [notificationsEnabled]);
  useEffect(() => { notificationPermissionRef.current = notificationPermission; }, [notificationPermission]);
  useEffect(() => { pageVisibleRef.current = pageVisible; }, [pageVisible]);
  useEffect(() => { alertsRef.current = alerts; }, [alerts]);
  useEffect(() => { recoveryRef.current = recovery; }, [recovery]);

  const addNotice = useCallback((
    code: WatchNoticeCode,
    tone: WatchNotice['tone'],
    sectionKey?: SectionKey,
    info?: string | Pick<WatchNotice, 'audible' | 'maximum'>,
  ) => {
    noticeId.current += 1;
    const notice: WatchNotice = {
      id: noticeId.current,
      ...(typeof info === 'string' ? { detail: info } : info),
      code,
      tone,
      ...(sectionKey === undefined ? {} : { sectionKey }),
    };
    setNotices((current) => [...current.slice(-5), notice]);
  }, []);

  /**
   * Records that a page-level notification is warranted.
   *
   * The ledger decides whether it is a repeat; the switch and the permission
   * decide whether it can be delivered at all. All three are asked here so
   * that a page which cannot post one never queues it -- a request nobody
   * will render is a promise the page cannot keep.
   */
  const canNotify = useCallback(
    () => notificationsEnabledRef.current && notificationPermissionRef.current === 'granted',
    [],
  );
  const queueNotification = useCallback((
    request: WatchNotificationRequest | null,
  ) => {
    if (request === null) return;
    setNotificationQueue((current) => [...current.slice(-7), request]);
  }, []);

  const updateTelemetryResource = useCallback((
    target: WatchTelemetryResourceState,
    update: (current: WatchTelemetryResourceState) => WatchTelemetryResourceState,
  ) => {
    setTelemetryResources((current) => {
      const existing = current.find((resource) => resource.key === target.key) ?? target;
      const nextResource = update(existing);
      const next = replaceByIdentity(current, nextResource, (resource) => resource.key);
      telemetryResourcesRef.current = next;
      return next;
    });
  }, []);

  const markTelemetryLoading = useCallback((target: WatchTelemetryResourceState) => {
    updateTelemetryResource(target, (current) => ({ ...current, loading: true }));
  }, [updateTelemetryResource]);

  /**
   * A read ended without an answer this page may put on the resource: only
   * `loading` moves, and only on a resource still on the desk -- a late
   * answer must not put back a row the user has taken off.
   */
  const settleTelemetryResource = useCallback((
    target: WatchTelemetryResourceState,
    loading: boolean,
  ) => {
    setTelemetryResources((current) => {
      const existing = current.find((resource) => resource.key === target.key);
      if (existing === undefined || existing.loading === loading) return current;
      const next = replaceByIdentity(current, { ...existing, loading }, (resource) => resource.key);
      telemetryResourcesRef.current = next;
      return next;
    });
  }, []);

  /** `loading` says whether another read for the same resource is still out. */
  const markTelemetrySuccess = useCallback((
    target: WatchTelemetryResourceState,
    freshness: OpenFreshnessV1,
    lastSuccessAt: string | null,
    loading: boolean,
  ) => {
    updateTelemetryResource(target, (current) => ({
      ...current,
      availability: lastSuccessAt === null || freshness.state === 'UNKNOWN'
        ? 'ERROR_NO_DATA'
        : freshness.state === 'STALE'
          ? 'LKG'
          : 'CURRENT',
      loading,
      lastSuccessAt,
      error: null,
    }));
  }, [updateTelemetryResource]);

  const markTelemetryFailure = useCallback((
    target: WatchTelemetryResourceState,
    error: unknown,
    loading: boolean,
  ) => {
    updateTelemetryResource(target, (current) => ({
      ...current,
      availability: current.lastSuccessAt === null ? 'ERROR_NO_DATA' : 'LKG',
      loading,
      error: telemetryError(error),
    }));
  }, [updateTelemetryResource]);

  /**
   * Runs one authority operation in the single ordered domain.
   *
   * The domain orders ANSWERS. It does not re-base gestures: what a
   * submission compares against is captured when the user clicks, not when
   * the operation reaches the front of the queue. Reading the latest snapshot
   * here instead would quietly apply each gesture to whatever the previous
   * one produced -- so a STOP still in flight, followed by a policy change on
   * the same section, would submit the second against the tombstone the first
   * had just written and start the watch the user had just stopped.
   */
  const runAuthority = useCallback(<T,>(
    operation: (sequence: number) => Promise<T>,
  ): Promise<T> => {
    authorityIssued.current += 1;
    const sequence = authorityIssued.current;
    const run = authorityQueue.current.then(
      () => operation(sequence),
      () => operation(sequence),
    );
    authorityQueue.current = run.then(() => undefined, () => undefined);
    return run;
  }, []);

  /**
   * Applies one authority answer, unless a later one has already landed.
   *
   * `evidence` is what the answer IS, not merely where it came from. A read
   * is this page asking the server what is running now; a mutation answer is
   * the server reporting what one write left behind, and it is issued
   * whether or not this page has a connection to hear an alert over. Both
   * carry an authority snapshot and both may settle uncertainty, but only
   * the first is evidence about the connection -- see the cutoff below.
   */
  const applyAuthority = useCallback((
    sequence: number,
    snapshot: WatchIntentSnapshot | null,
    status: WatchIntentStatus,
    evidence: WatchAuthorityEvidence,
  ) => {
    if (sequence < authorityApplied.current) return;
    authorityApplied.current = sequence;
    intentSnapshotRef.current = snapshot;
    intentStatusRef.current = status;
    setIntentSnapshot(snapshot);
    setIntentStatus(status);
    if (status !== 'READY' || snapshot === null) return;
    // A successful read is the newer answer for everything this page saw stop
    // BEFORE it was asked for. Evidence from after it stands.
    let cleared = false;
    for (const [identity, at] of [...disprovedAt.current]) {
      if (sequence <= at) continue;
      disprovedAt.current.delete(identity);
      cleared = true;
    }
    if (cleared) setDisproved(new Set(disprovedAt.current.keys()));
    // A mutation's own answer settles it, and so does any later answer.
    // Anything issued EARLIER describes the world before the submission and
    // says nothing about whether it took effect.
    let settled = false;
    for (const [identity, pending] of [...uncertainAt.current]) {
      if (sequence < pending.at) continue;
      uncertainAt.current.delete(identity);
      settled = true;
    }
    if (settled) {
      setUncertain([...uncertainAt.current.values()].map((pending) => pending.section));
    }
    // The socket-wide cutoff is lifted only by a READ this page asked for
    // after the socket was open again. Two things it is not. A read that
    // crossed the close, however late it lands, is an answer about a
    // connection that no longer exists. And a mutation's answer is not this
    // evidence at all, whenever it was issued: a PUT says what the authority
    // now holds, which is a statement about the server's intent and not about
    // whether THIS page can hear the watch it describes. Letting a write
    // relight the desk would mean a user who pressed a button over a dead
    // socket got a green light for it.
    if (
      evidence === 'READ'
      && socketCutoffRef.current
      && cutoffReleaseAt.current !== null
      && sequence > cutoffReleaseAt.current
    ) {
      socketCutoffRef.current = false;
      cutoffReleaseAt.current = null;
      setSocketCutoff(false);
    }
    // Every row that could still name a physical watch, not only the ones the
    // user currently wants: a teardown in progress and a materialization the
    // server still reports both outlive `policy`.
    setTrustedIdentities(snapshot.entries.flatMap((entry) =>
      entry.policy === null && !entry.stopping && entry.running === null
        ? []
        : [entry.section]));
    setTrustedTelemetryIdentities(snapshot.entries.flatMap((entry) =>
      entry.running === null && !entry.stopping ? [] : [entry.section]));
  }, []);

  /**
   * Whether this Section has a submission whose outcome is not known.
   *
   * The ONE authority every gate asks, and it is the map `markUncertain`
   * writes rather than anything derived from it by a render. `uncertain` --
   * the state, and everything memoised from it -- is how the answer is
   * DISPLAYED, and it necessarily lags by a render; a gate that read the
   * displayed copy would be answering about the page as it was drawn before
   * the request went out, which is exactly the moment a second gesture is
   * made. Two sources here means two answers, and the one the gates got was
   * the stale one.
   */
  const isUncertain = useCallback(
    (section: SectionKey): boolean => uncertainAt.current.has(sectionIdentity(section)),
    [],
  );

  /**
   * Records that a submission for this Section is in flight and its outcome
   * is not known.
   *
   * Called as the operation reaches the front of the queue and immediately
   * before the request goes out, so the page stops asserting the pre-gesture
   * state from the moment the gesture is actually asked. The map is written
   * SYNCHRONOUSLY here, and that is what the gates read: from this line on,
   * within the same turn, the Section cannot be submitted again or removed.
   */
  const markUncertain = useCallback((section: SectionKey, sequence: number) => {
    uncertainAt.current.set(sectionIdentity(section), { at: sequence, section });
    setUncertain([...uncertainAt.current.values()].map((pending) => pending.section));
  }, []);

  /**
   * Records first-hand evidence that a named Section is no longer being
   * watched.
   *
   * Per-Section, and only per-Section. Losing the socket entirely is not a
   * longer list of Sections -- there may be none to list -- so that is
   * recorded as a cutoff over every answer instead. See `socketCutoff`.
   */
  const disprove = useCallback((sections: readonly SectionKey[]) => {
    const identities = sections.map(sectionIdentity);
    if (identities.length === 0) return;
    for (const identity of identities) disprovedAt.current.set(identity, authorityIssued.current);
    setDisproved(new Set(disprovedAt.current.keys()));
  }, []);

  /**
   * Re-reads the server's intent.
   *
   * A failure clears the snapshot rather than keeping the last good one. The
   * whole value of this projection is that it is the server's current answer;
   * a stale copy would still render a green light, and the user would have no
   * way to tell it apart from a live one.
   */
  const refreshIntent = useCallback(async () => {
    if (intent === undefined) return;
    setIntentStatus((current) => (current === 'READY' ? current : 'LOADING'));
    await runAuthority(async (sequence) => {
      try {
        applyAuthority(sequence, await intent.read(), 'READY', 'READ');
      } catch {
        applyAuthority(sequence, null, 'FAILED', 'READ');
        addNotice('COMMAND_FAILED', 'ALERT');
      }
    });
  }, [addNotice, applyAuthority, intent, runAuthority]);

  /**
   * Submits one intent change against the snapshot the page was showing when
   * the user made the gesture.
   *
   * The snapshot is captured HERE, synchronously, and not re-read when the
   * operation runs. That is the whole contract of `WatchIntentPort.submit`: a
   * compare-and-swap is only a safeguard if it compares against the state the
   * user was actually looking at. Re-basing onto whatever the queue has since
   * produced turns "refuse this, the world moved" into "apply it anyway",
   * which is how a STOP and a policy change clicked in that order end with
   * the section watched again.
   *
   * A conflict re-reads and stops. It never resubmits: the revision the page
   * held is stale precisely because someone changed the same section, and
   * replaying the user's gesture against the new state would apply a decision
   * they made about a state that no longer exists.
   */
  const submitAgainst = useCallback(async (
    section: SectionKey,
    policy: WatchPolicyV1 | null,
    basis: WatchIntentSnapshot,
  ): Promise<boolean> => {
    if (intent === undefined) return false;
    // A Section whose last submission has not been answered may not be
    // submitted again. The page does not know what the server did with the
    // first one, so the second would be a decision made about a state nobody
    // can vouch for -- and re-sending the first is exactly the automatic
    // replay this surface must never do.
    //
    // Asked of `uncertainAt`, which `markUncertain` writes as the request
    // goes out, and not of anything a render produces from it. The whole
    // window this gate exists for is the one BEFORE React has re-rendered:
    // two gestures inside one turn -- a second press, a Remove -- reach a
    // mirror updated by an effect while it still says the section is free,
    // and the second PUT goes out against a state the first may already have
    // replaced.
    if (isUncertain(section)) {
      addNotice('COMMAND_FAILED', 'ALERT', section);
      return false;
    }
    const settled = await runAuthority(async (sequence) => {
      markUncertain(section, sequence);
      try {
        const result = await intent.submit({ section, policy }, basis);
        // The answer updates the authority the page renders and settles this
        // Section, and does not lift the connection cutoff.
        if (result.snapshot !== null) {
          applyAuthority(sequence, result.snapshot, 'READY', 'MUTATION');
        }
        if (result.outcome === 'COMMITTED') return 'COMMITTED' as const;
        addNotice(
          result.outcome === 'AT_CAPACITY'
            ? 'SELECTION_LIMIT'
            : result.outcome === 'CONFLICT'
              ? 'START_REJECTED'
              : 'COMMAND_FAILED',
          'ALERT',
          section,
          result.maximum === null ? undefined : { maximum: result.maximum },
        );
        return result.snapshot === null ? 'REREAD' as const : 'REFUSED' as const;
      } catch {
        addNotice('COMMAND_FAILED', 'ALERT', section);
        return 'REREAD' as const;
      }
    });
    // The re-read is its own operation in the same domain, so it can never
    // land before the answer that asked for it -- and it is never the user's
    // gesture sent again. The revision they held is stale precisely because
    // the state changed. It is also what settles the Section: until it comes
    // back, the row stays unusable rather than falling back to what the page
    // held before the gesture.
    if (settled === 'REREAD') await refreshIntent();
    return settled === 'COMMITTED';
  }, [addNotice, applyAuthority, intent, isUncertain, markUncertain, refreshIntent, runAuthority]);

  /**
   * The snapshot a gesture made right now compares against, or `null` when
   * there is nothing trustworthy to compare against at all.
   */
  const gestureBasis = useCallback((): WatchIntentSnapshot | null => {
    if (intentStatusRef.current !== 'READY') return null;
    return intentSnapshotRef.current;
  }, []);

  const submitIntent = useCallback(async (
    section: SectionKey,
    policy: WatchPolicyV1 | null,
  ): Promise<boolean> => {
    if (intent === undefined) return false;
    const basis = gestureBasis();
    // Nothing trustworthy to compare against, so there is nothing to submit:
    // re-read and let the user decide again against a state they can see.
    if (basis === null) {
      await refreshIntent();
      return false;
    }
    return await submitAgainst(section, policy, basis);
  }, [gestureBasis, intent, refreshIntent, submitAgainst]);

  /**
   * Runs several submissions against ONE basis, in order, stopping at the
   * first that is not committed.
   *
   * Sequential because the alternative races the batch against itself -- two
   * writes to the same authority in flight at once, one of which must lose.
   * One basis because the whole point of a batch is that the user pressed
   * once, about one screen: an item that compared against what the item
   * before it produced would be applying the user's decision to a state they
   * never saw, and would overwrite a change another tab made to it instead of
   * being refused.
   */
  const runIntentBatch = useCallback(async (
    basis: WatchIntentSnapshot,
    items: readonly WatchIntentBatchItem[],
  ) => {
    if (intent?.submitBatch !== undefined && items.length > 1) {
      const blocked = items.find((item) => isUncertain(item.sectionKey));
      if (blocked !== undefined) {
        addNotice('COMMAND_FAILED', 'ALERT', blocked.sectionKey);
        return;
      }
      const settled = await runAuthority(async (sequence) => {
        for (const item of items) markUncertain(item.sectionKey, sequence);
        try {
          const result = await intent.submitBatch!(
            items.map(({ sectionKey, policy }) => ({ section: sectionKey, policy })),
            basis,
          );
          if (result.snapshot !== null) {
            applyAuthority(sequence, result.snapshot, 'READY', 'MUTATION');
          }
          if (result.outcome === 'COMMITTED') return 'COMMITTED' as const;
          addNotice(
            result.outcome === 'AT_CAPACITY'
              ? 'SELECTION_LIMIT'
              : result.outcome === 'CONFLICT'
                ? 'START_REJECTED'
                : 'COMMAND_FAILED',
            'ALERT',
            undefined,
            result.maximum === null ? undefined : { maximum: result.maximum },
          );
          return result.snapshot === null ? 'REREAD' as const : 'REFUSED' as const;
        } catch {
          addNotice('COMMAND_FAILED', 'ALERT');
          return 'REREAD' as const;
        }
      });
      if (settled === 'REREAD') await refreshIntent();
      return;
    }
    for (const item of items) {
      if (!await submitAgainst(item.sectionKey, item.policy, basis)) break;
    }
  }, [
    addNotice,
    applyAuthority,
    intent,
    isUncertain,
    markUncertain,
    refreshIntent,
    runAuthority,
    submitAgainst,
  ]);

  const submitIntentBatch = useCallback(async (
    plan: (basis: WatchIntentSnapshot) => readonly WatchIntentBatchItem[],
  ) => {
    if (intent === undefined) return;
    const basis = gestureBasis();
    if (basis === null) {
      await refreshIntent();
      return;
    }
    await runIntentBatch(basis, plan(basis));
  }, [gestureBasis, intent, refreshIntent, runIntentBatch]);

  const send = useCallback((command: WatchClientCommandV1): boolean => {
    try {
      runtime.watch.send(command);
      return true;
    } catch (error) {
      addNotice('COMMAND_FAILED', 'ALERT', undefined, error instanceof Error ? error.message : undefined);
      return false;
    }
  }, [addNotice, runtime]);

  const sendQueuedStart = useCallback(() => {
    const queued = queuedStart.current;
    if (queued === null || queued.length === 0 || runtime.watch.state !== 'OPEN') return;
    // Both a first connection and a reconnect can open after a window change.
    const cleared = new Set<string>();
    const terms = watchableTermsRef.current;
    const items = terms === null ? queued : queued.filter(({ sectionKey }) => {
      if (terms.has(sectionKey.term)) return true;
      const key = sectionIdentity(sectionKey);
      connectionIntents.current.delete(key);
      cleared.add(key);
      return false;
    });
    if (cleared.size > 0) bumpConnectionPlan();
    queuedStart.current = null;
    if (items.length > 0 && !send({ type: 'START_WATCH', items })) {
      for (const item of items) cleared.add(sectionIdentity(item.sectionKey));
    }
    if (cleared.size === 0) return;
    for (const key of cleared) pendingPolicies.current.delete(key);
    setPending((current) => {
      const next = current.filter((key) => !cleared.has(sectionIdentity(key)));
      pendingRef.current = next;
      return next;
    });
  }, [bumpConnectionPlan, runtime, send]);

  const isBatchRelevant = useCallback((batch: TermCampusKey): boolean =>
    selectedRef.current.some((section) => sameBatch(section, batch))
      || activeRef.current.some((watch) => sameBatch(watch.sectionKey, batch))
      || authorityTelemetryRef.current.some((section) => sameBatch(section, batch)), []);

  const cancelScheduledBatchStatus = useCallback((identity: string) => {
    const timer = batchStatusTimers.current.get(identity);
    if (timer === undefined) return;
    globalThis.clearTimeout(timer);
    batchStatusTimers.current.delete(identity);
  }, []);

  const isSectionRelevant = useCallback((sectionKey: SectionKey): boolean =>
    selectedRef.current.some((section) => sameSection(section, sectionKey))
      || activeRef.current.some((watch) => sameSection(watch.sectionKey, sectionKey))
      || authorityTelemetryRef.current.some((section) => sameSection(section, sectionKey)), []);

  /**
   * Books one finished Section read against its resource.
   *
   * The ledger is settled first, whatever happens next, so `loading` can only
   * say a read is out while one is. The answer then goes on the resource
   * unless the Section has left the desk, a newer answer is already on it,
   * the desk was reset while the read was out, or the pass was cancelled
   * before the read could fail honestly -- and in EVERY one of those cases
   * `loading` still moves. Which answers may be SHOWN and whether a read is
   * still out are different questions, and a read this page issued has ended
   * whatever it decided to do with what came back: returning early here is
   * how a row that was marked "reading" keeps saying so for ever, because
   * nothing else will ever put that mark down. A row the desk no longer
   * holds is protected by `settleTelemetryResource`, which will not put one
   * back. The status replaces the content only when nothing newer has been
   * asked for since: a follow-up that started on this answer is not newer
   * than it; an observation that arrived during the read is.
   */
  const applySectionRead = useCallback((
    sectionKey: SectionKey,
    revision: number,
    epoch: number,
    answer: TelemetryAnswer<OpenSectionStatusV1>,
    cancelled: boolean,
  ) => {
    const target = sectionTelemetryTarget(sectionKey);
    const read = settleTelemetryRead(telemetryReads.current, target.key, revision);
    const usable = isSectionRelevant(sectionKey)
      && telemetryEpoch.current === epoch
      && read.ordered
      && !(cancelled && answer.kind === 'FAILED');
    if (!usable) {
      settleTelemetryResource(target, read.loading);
      return;
    }
    recordTelemetryAnswer(telemetryReads.current, target.key, revision);
    if (answer.kind === 'FAILED') {
      markTelemetryFailure(target, answer.error, read.loading);
      return;
    }
    if (read.newest) {
      setSectionStatuses((current) => replaceByIdentity(
        current,
        answer.status,
        (value) => sectionIdentity(value.sectionKey),
      ));
    }
    markTelemetrySuccess(
      target,
      answer.status.freshness,
      sectionLastSuccessAt(answer.status),
      read.loading,
    );
  }, [isSectionRelevant, markTelemetryFailure, markTelemetrySuccess, settleTelemetryResource]);

  /** The batch half of `applySectionRead`. `batch` must already be projected. */
  const applyBatchRead = useCallback((
    batch: TermCampusKey,
    revision: number,
    epoch: number,
    answer: TelemetryAnswer<OpenRefreshStatusV1>,
    cancelled: boolean,
  ) => {
    const target = batchTelemetryTarget(batch);
    const read = settleTelemetryRead(telemetryReads.current, target.key, revision);
    const usable = isBatchRelevant(batch)
      && telemetryEpoch.current === epoch
      && read.ordered
      && !(cancelled && answer.kind === 'FAILED');
    if (!usable) {
      settleTelemetryResource(target, read.loading);
      return;
    }
    recordTelemetryAnswer(telemetryReads.current, target.key, revision);
    if (answer.kind === 'FAILED') {
      markTelemetryFailure(target, answer.error, read.loading);
      return;
    }
    if (read.newest) {
      setBatchStatuses((current) => replaceByIdentity(
        current,
        answer.status,
        (value) => batchIdentity(value.batch),
      ));
    }
    markTelemetrySuccess(
      target,
      answer.status.freshness,
      batchLastSuccessAt(answer.status),
      read.loading,
    );
  }, [isBatchRelevant, markTelemetryFailure, markTelemetrySuccess, settleTelemetryResource]);

  /** One status read for one batch. `batch` must already be projected. */
  const readBatchStatus = useCallback(async (batch: TermCampusKey) => {
    const target = batchTelemetryTarget(batch);
    // This read is issued now, so it already answers for any observation
    // that was still waiting for its coalescing window to close.
    cancelScheduledBatchStatus(batchIdentity(batch));
    const epoch = telemetryEpoch.current;
    const revision = beginTelemetryRead(telemetryReads.current, target.key);
    markTelemetryLoading(target);
    const answer = await readTelemetry(
      () => runtime.product.openStatus({ contractVersion: 1, batch }),
      normalizeBatchStatus,
    );
    applyBatchRead(batch, revision, epoch, answer, false);
  }, [applyBatchRead, cancelScheduledBatchStatus, markTelemetryLoading, runtime]);

  /**
   * Reads one batch's status now, then once more if anything asked for it
   * while the read was in flight.
   *
   * The argument is projected to `{term, campus}` here, so a caller that
   * hands over a Section key -- or anything else that merely looks like a
   * batch key -- cannot put extra fields on the wire.
   */
  const loadBatchStatus = useCallback(async (input: TermCampusKey) => {
    const batch = batchOf(input);
    const identity = batchIdentity(batch);
    do {
      await readBatchStatus(batch);
    } while (batchStatusFollowUps.current.delete(identity) && isBatchRelevant(batch));
  }, [isBatchRelevant, readBatchStatus]);

  /**
   * Asks for a batch's status once the current burst of observations settles.
   *
   * Trailing debounce keyed by batch identity: every observation restarts the
   * window, and when it closes the page issues ONE read for that batch. A
   * batch that already has a read in flight is not asked twice at once; it
   * is marked for at most one follow-up, which `loadBatchStatus` runs when
   * the in-flight read returns.
   */
  const scheduleBatchStatus = useCallback((input: TermCampusKey) => {
    const batch = batchOf(input);
    const identity = batchIdentity(batch);
    cancelScheduledBatchStatus(identity);
    batchStatusTimers.current.set(identity, globalThis.setTimeout(() => {
      batchStatusTimers.current.delete(identity);
      if (!isBatchRelevant(batch)) return;
      if (telemetryReadInFlight(telemetryReads.current, batchTelemetryFailureKey(batch))) {
        batchStatusFollowUps.current.add(identity);
        return;
      }
      void loadBatchStatus(batch);
    }, BATCH_STATUS_COALESCE_MILLISECONDS));
  }, [cancelScheduledBatchStatus, isBatchRelevant, loadBatchStatus]);

  const clearScheduledBatchStatuses = useCallback(() => {
    for (const timer of batchStatusTimers.current.values()) globalThis.clearTimeout(timer);
    batchStatusTimers.current.clear();
    batchStatusFollowUps.current.clear();
  }, []);

  const clearSelectionTelemetryTimer = useCallback(() => {
    if (selectionTelemetryTimer.current === null) return;
    globalThis.clearTimeout(selectionTelemetryTimer.current);
    selectionTelemetryTimer.current = null;
  }, []);

  const loadSectionStatus = useCallback(async (sectionKey: SectionKey) => {
    const target = sectionTelemetryTarget(sectionKey);
    const epoch = telemetryEpoch.current;
    const revision = beginTelemetryRead(telemetryReads.current, target.key);
    markTelemetryLoading(target);
    const answer = await readTelemetry(
      () => runtime.product.openSectionStatus({ contractVersion: 1, sectionKey }),
      normalizeSectionStatus,
    );
    applySectionRead(sectionKey, revision, epoch, answer, false);
  }, [applySectionRead, markTelemetryLoading, runtime]);

  const startContinuousAudio = useCallback((nextVolume: number, nextMuted: boolean) => {
    const outcome = audioController.startContinuous(nextVolume, nextMuted);
    if (outcome === 'AUTOPLAY_BLOCKED') {
      audioStateRef.current = 'BLOCKED';
      setAudioState('BLOCKED');
      addNotice('AUDIO_BLOCKED', 'ALERT');
    } else if (outcome === 'FAILED') {
      audioStateRef.current = 'FAILED';
      setAudioState('FAILED');
      addNotice('AUDIO_FAILED', 'ALERT');
    }
    return outcome;
  }, [addNotice, audioController]);

  useEffect(() => {
    const normalized = Math.min(
      100,
      Math.max(0, Number.isFinite(initialVolume) ? initialVolume : 70),
    );
    if (normalized === volumeRef.current) return;
    volumeRef.current = normalized;
    setVolumeState(normalized);
    if (continuousEpisodeIdsRef.current.length > 0) {
      startContinuousAudio(normalized, mutedRef.current);
    }
  }, [initialVolume, startContinuousAudio]);

  const handleServerEvent = useCallback((
    envelope: WsServerEnvelope<WatchServerEventV1>,
  ) => {
    const event = envelope.payload;
    if (event.type === 'START_RESULT') {
      const completedKeys = event.result.items.map((item) => sectionIdentity(item.sectionKey));
      setPending((current) => {
        const next = current.filter((key) => !completedKeys.includes(sectionIdentity(key)));
        pendingRef.current = next;
        return next;
      });
      for (const item of event.result.items) {
        const identity = sectionIdentity(item.sectionKey);
        if (item.status === 'ACTIVE') {
          const policy = pendingPolicies.current.get(identity) ?? DEFAULT_WATCH_POLICY;
          setActive((current) => replaceByIdentity(current, {
            activeWatchId: item.activeWatchId,
            sectionKey: item.sectionKey,
            startedAt: item.startedAt,
            policy,
          }, (value) => sectionIdentity(value.sectionKey)));
        } else {
          if (intent === undefined && item.reason === 'TERM_OUT_OF_RANGE'
            && connectionIntents.current.delete(identity)) {
            bumpConnectionPlan();
          }
          addNotice('START_REJECTED', 'ALERT', item.sectionKey, item.reason);
        }
        pendingPolicies.current.delete(identity);
      }
      // The server just changed what is RUNNING. With durable intent that is
      // a fact about the authority projection, not about this frame: a
      // section that was preparing is now watching, and only the ordered read
      // can say so. Without it a restored section stays "preparing" forever
      // while a watch runs behind it.
      if (intent !== undefined) void refreshIntent();
      return;
    }
    if (event.type === 'WATCH_STOPPED') {
      announcedAudioCaps.current.delete(event.stopped.activeWatchId);
      // The server says this watch ended. Whatever ended it, re-arming it on
      // the next reconnect would be this page reviving something it was told
      // is over; the user can start it again if that is what they want.
      if (connectionIntents.current.delete(sectionIdentity(event.stopped.sectionKey))) {
        bumpConnectionPlan();
      }
      setActive((current) => current.filter((watch) => watch.activeWatchId !== event.stopped.activeWatchId));
      setObservations((current) => current.filter((observation) =>
        !sameSection(observation.sectionKey, event.stopped.sectionKey)));
      setEpisodes((current) => current.filter((episode) => episode.activeWatchId !== event.stopped.activeWatchId));
      setAlerts((current) => current.filter((alert) => alert.episode.activeWatchId !== event.stopped.activeWatchId));
      addNotice('WATCH_STOPPED', 'STATUS', event.stopped.sectionKey, event.stopped.reason);
      // This frame is not a hint that the projection may be stale: it is the
      // server saying the physical watch ended. The green light goes out on
      // the frame, and the re-read that follows is how the page learns what
      // the server intends to do next -- not what it waits for before telling
      // the truth about what is running. A GET can hang.
      if (intent !== undefined) {
        disprove([event.stopped.sectionKey]);
        void refreshIntent();
      }
      return;
    }
    if (event.type === 'OPEN_OBSERVATION') {
      const observation = event.fanout.observation;
      setObservations((current) => replaceByIdentity(
        current,
        observation,
        (value) => sectionIdentity(value.sectionKey),
      ));
      const projected = normalizeSectionStatus({
        contractVersion: 1,
        sectionKey: observation.sectionKey,
        state: observation.state,
        lastObservationId: observation.observationId,
        catalogContentVersion: observation.catalogContentVersion,
        freshness: {
          state: 'FRESH',
          observedAt: observation.observedAt,
          freshUntil: observation.freshUntil,
          lastKnownGoodAgeSeconds: 0,
          uncertainty: null,
        },
        schedulerLagMilliseconds: observation.schedulerLagMilliseconds,
        counterSnapshot: observation.counterSnapshot,
      });
      // Newer than any REST read of this Section still out: such a read must
      // still settle its row, but its status no longer replaces this one.
      supersedeTelemetryReads(telemetryReads.current, sectionTelemetryFailureKey(projected.sectionKey));
      setSectionStatuses((current) => replaceByIdentity(
        current,
        projected,
        (value) => sectionIdentity(value.sectionKey),
      ));
      scheduleBatchStatus(observation.batch);
      return;
    }
    if (event.type === 'EPISODE_UPDATED') {
      setEpisodes((current) => replaceByIdentity(current, event.episode, (value) => value.episodeId));
      return;
    }
    if (event.type === 'ALERT_UPDATED') {
      if (!event.alert.visible || event.alert.disposition === 'CLOSED' || event.alert.disposition === 'DISMISSED') {
        setAlerts((current) => current.filter((alert) => alert.alertId !== event.alert.alertId));
      } else {
        setAlerts((current) => replaceByIdentity(current, event.alert, (value) => value.alertId));
      }
      alertEpisodeByWatch.current.set(
        event.alert.episode.activeWatchId,
        event.alert.episode.episodeId,
      );
      if (!announcedAlerts.current.has(event.alert.alertId) && event.alert.visible) {
        announcedAlerts.current.add(event.alert.alertId);
        const announcer: WatchNotice = {
          id: ++noticeId.current,
          code: 'WATCH_ALERT_OPEN',
          tone: 'ALERT',
          sectionKey: event.alert.episode.sectionKey,
          detail: 'OPEN_ALERT',
        };
        setNotices((current) => [...current.slice(-5), announcer]);
        // A section opened. If the page cannot be seen, or its audio cannot
        // actually play, the on-page alert is not something the user is going
        // to notice -- which is the whole case a page-level notification
        // exists for. A page that is visible with working audio gets nothing
        // here; if its cue then fails, the branch below covers it.
        if (canNotify() && (!pageVisibleRef.current || audioStateRef.current !== 'READY')) {
          queueNotification(notificationLedger.current.request(
            'SECTION_OPEN',
            `episode:${event.alert.episode.episodeId}`,
            event.alert.episode.sectionKey,
          ));
        }
      }
      return;
    }
    if (event.type === 'AUDIO_DISPOSITION') {
      const disposition = event.audio;
      if (disposition.disposition === 'CUE_REQUESTED') {
        announcedAudioCaps.current.delete(disposition.cue.activeWatchId);
        const outcome = audioController.play(disposition.cue, volumeRef.current, mutedRef.current);
        if (outcome === 'AUTOPLAY_BLOCKED') {
          audioStateRef.current = 'BLOCKED';
          setAudioState('BLOCKED');
          addNotice('AUDIO_BLOCKED', 'ALERT', disposition.cue.sectionKey);
        } else if (outcome === 'FAILED') {
          audioStateRef.current = 'FAILED';
          setAudioState('FAILED');
          addNotice('AUDIO_FAILED', 'ALERT', disposition.cue.sectionKey);
        }
        // The ordering hole this fills: the alert arrived while the page
        // looked healthy -- visible, audio READY -- so nothing was posted for
        // it, and only now does the page learn that the sound did not play.
        // Keyed by the same subject as the alert, so a section that was
        // already announced is not announced twice.
        if (canNotify() && (outcome === 'AUTOPLAY_BLOCKED' || outcome === 'FAILED')) {
          queueNotification(notificationLedger.current.request(
            'CUE_FAILED',
            cueSubject(disposition.cue, alertEpisodeByWatch.current),
            disposition.cue.sectionKey,
          ));
        }
        send({
          type: 'REPORT_CUE_OUTCOME',
          report: {
            cueId: disposition.cue.cueId,
            activeWatchId: disposition.cue.activeWatchId,
            sectionKey: disposition.cue.sectionKey,
            outcome,
            reportedAt: new Date().toISOString(),
          },
        });
      } else if (disposition.disposition === 'CUE_QUEUED') {
        addNotice('AUDIO_CUE_QUEUED', 'STATUS', disposition.sectionKey);
      } else if (disposition.disposition === 'SILENT_MAX_AUDIBLE') {
        if (!announcedAudioCaps.current.has(disposition.activeWatchId)) {
          announcedAudioCaps.current.add(disposition.activeWatchId);
          addNotice('AUDIO_CAP_REACHED', 'ALERT', disposition.sectionKey, {
            audible: { count: disposition.audibleCount, limit: disposition.maxAudible },
          });
        }
      } else if (disposition.disposition === 'CONTINUOUS_MIXER_ACTIVE') {
        continuousEpisodeIdsRef.current = disposition.episodeIds;
        setContinuousEpisodeIds(disposition.episodeIds);
        startContinuousAudio(volumeRef.current, mutedRef.current);
      } else if (disposition.disposition === 'CONTINUOUS_MIXER_STOPPED') {
        continuousEpisodeIdsRef.current = [];
        setContinuousEpisodeIds([]);
        audioController.stopContinuous();
      }
    }
  }, [addNotice, audioController, bumpConnectionPlan, canNotify, disprove, intent, queueNotification, refreshIntent, scheduleBatchStatus, send, startContinuousAudio]);

  useEffect(() => {
    const unsubscribeEvents = runtime.watch.subscribe(handleServerEvent);
    const unsubscribeRecovery = runtime.watch.subscribeRecovery?.((next) => {
      recoveryRef.current = next;
      setRecovery(next);
      if (next.phase === 'IDLE') {
        outageSince.current = null;
        outageAnnounced.current = false;
        notificationLedger.current.clearOutage();
        return;
      }
      // The first attempt of an outage is what dates it. Later attempts are
      // the same outage getting longer, and re-dating it there would mean the
      // two-minute promise could never come due on a page that keeps
      // retrying -- which is exactly the page it is for.
      if (next.phase !== 'STOPPED_BY_USER' && outageSince.current === null) {
        outageSince.current = now();
      }
    });
    const unsubscribeContact = runtime.watch.subscribeContact?.((at) => {
      setLastContactAt(at);
      setContactEvaluatedAt(at);
    });
    const unsubscribeState = runtime.watch.subscribeState((next) => {
      setConnection(next);
      if (next === 'OPEN') {
        // Whether this page already has a START on its way for this press.
        // The first Start opens the socket itself and queues its own frame;
        // re-arming there would send the same frame twice and arm every
        // Section the user pressed once, twice. An attempt that FAILED before
        // opening has no queued frame left -- the close cleared it -- and the
        // user's decision is still standing, so that one is re-armed.
        const alreadySending = queuedStart.current !== null;
        hadConnection.current = true;
        setLastContactAt(runtime.watch.lastContactAt);
        setContactEvaluatedAt(now());
        // The cutoff is not lifted here. A socket being open again says the
        // page COULD learn what is running; it does not say what is. Only a
        // read issued from this point on can, so this is the line the release
        // is measured from.
        if (socketCutoffRef.current) cutoffReleaseAt.current = authorityIssued.current;
        sendQueuedStart();
        // Rebuilding what this page had running is only for a target with no
        // durable intent. Where the server holds the intent it also holds the
        // watches, and re-arming from here would be this page asserting a
        // second answer to a question the authority has already answered.
        if (intent === undefined && !alreadySending && connectionIntents.current.size > 0) {
          const items = [...connectionIntents.current.values()];
          for (const item of items) {
            pendingPolicies.current.set(sectionIdentity(item.sectionKey), item.policy);
          }
          const sections = items.map((item) => item.sectionKey);
          pendingRef.current = sections;
          setPending(sections);
          queuedStart.current = items;
          sendQueuedStart();
        }
      } else if (next === 'CLOSED' || next === 'ERROR') {
        const connectionOwnedState = hadConnection.current
          || queuedStart.current !== null
          || activeRef.current.length > 0;
        hadConnection.current = false;
        startAttempt.current += 1;
        startingRef.current = false;
        setStarting(false);
        announcedAudioCaps.current.clear();
        queuedStart.current = null;
        pendingPolicies.current.clear();
        pendingRef.current = [];
        setPending([]);
        setActive([]);
        setObservations([]);
        setEpisodes([]);
        setAlerts([]);
        // The durable-intent projection needs the same treatment, and does
        // not get it from `setActive([])`: the socket this page watched
        // through is gone, so the last read's `materialized` rows are no
        // longer something this page can assert. Without this the badge, the
        // active count and the connection line all keep saying "watching"
        // over a closed socket until some future GET happens to disagree.
        //
        // Recorded as a cutoff over every answer rather than as a list of
        // Sections, because the list can be empty and the statement still
        // true: a page whose first read had not landed, or whose rows were
        // all still preparing, has nothing to name -- and a read issued
        // before the close, returning RUNNING after it, would light the whole
        // desk up over a socket that is gone.
        socketCutoffRef.current = true;
        cutoffReleaseAt.current = null;
        setSocketCutoff(true);
        continuousEpisodeIdsRef.current = [];
        setContinuousEpisodeIds([]);
        audioController.stopContinuous();
        setLastContactAt(null);
        setContactEvaluatedAt(now());
        // One announcement per outage, not one per attempt. Recovery makes a
        // dropped connection a repeating event, and the toast region keeps
        // only the last six notices -- an unannotated loop would push every
        // other message the user needs off the screen while telling them the
        // same thing each time.
        if (connectionOwnedState && !outageAnnounced.current) {
          outageAnnounced.current = true;
          addNotice('CONNECTION_LOST', 'ALERT');
        }
      }
    });
    return () => {
      unsubscribeEvents();
      unsubscribeRecovery?.();
      unsubscribeContact?.();
      unsubscribeState();
    };
  }, [addNotice, audioController, disprove, handleServerEvent, intent, now, runtime, sendQueuedStart]);

  // The first read, and the reconnection of intent to what is running.
  //
  // The second half matters as much as the first. The server materializes
  // stored intent when a page ATTACHES, which happens after this component
  // has already read once -- so the first read legitimately shows sections
  // as preparing. Re-reading when the socket reaches OPEN is what turns them
  // green, and it is driven by this page's own connection rather than by
  // anything another tab did, so it introduces no cross-tab live sync.
  useEffect(() => {
    if (intent === undefined) return;
    void refreshIntent();
  }, [intent, refreshIntent]);

  useEffect(() => {
    if (intent === undefined) return;
    const previous = intentConnection.current;
    intentConnection.current = connection;
    // The mount read above covers the state the page started in. Only a
    // TRANSITION into OPEN is new information: the server materializes
    // stored intent when a page attaches, so this is the read that turns a
    // restored section green.
    if (previous !== null && previous !== 'OPEN' && connection === 'OPEN') {
      void refreshIntent();
    }
  }, [connection, intent, refreshIntent]);

  // A page with standing intent is an audience for it: the server tears every
  // physical watch down when the last page leaves, so a restored session only
  // comes back to life because a page attached.
  //
  // Gated on what the transport is DOING, not only on the socket's state. A
  // closed socket is closed for two very different reasons, and `connect()`
  // is an explicit user decision that clears the Disconnect barrier and
  // restarts the backoff at one second. Calling it from a render would mean a
  // Disconnect is undone by the next re-render, and a page waiting out a
  // thirty-second backoff reattempts immediately, forever.
  useEffect(() => {
    if (intent === undefined || intentStatus !== 'READY') return;
    if (recovery.phase !== 'IDLE') return;
    const wanted = intentSnapshot?.entries.some((entry) => entry.policy !== null) === true;
    if (wanted && runtime.watch.state !== 'OPEN' && runtime.watch.state !== 'CONNECTING') {
      runtime.watch.connect();
    }
  }, [intent, intentSnapshot, intentStatus, recovery, runtime]);

  /**
   * Re-checks the whole chain whenever the page's circumstances change.
   *
   * Visibility is both an input to ring ④ and the moment a system is most
   * likely to have suspended the audio context without saying so, so the two
   * are checked together: coming back from hidden re-reads the browser's
   * audio state and repairs it if it can, rather than trusting what the page
   * believed before it was put to sleep.
   */
  useEffect(() => {
    if (typeof document === 'undefined') return undefined;
    const recheck = () => {
      const visible = readVisibility();
      pageVisibleRef.current = visible;
      setPageVisible(visible);
      setNotificationPermission(notificationPort.permission);
      setContactEvaluatedAt(now());
      if (!visible) return;
      void audioController.heal().then((state) => {
        if (state === null || !audioProviderMounted.current) return;
        // A repair may not unmute: silence the user chose is not a fault.
        if (audioStateRef.current === 'UNLOCKING') return;
        audioStateRef.current = state;
        setAudioState(state);
      });
    };
    document.addEventListener('visibilitychange', recheck);
    globalThis.addEventListener?.('pageshow', recheck);
    return () => {
      document.removeEventListener('visibilitychange', recheck);
      globalThis.removeEventListener?.('pageshow', recheck);
    };
  }, [audioController, notificationPort, now, readVisibility]);

  /**
   * Follows the browser's own audio state.
   *
   * The controller repairs itself; this is how the page's copy stops being a
   * memory of what audio could do the last time anyone asked.
   */
  useEffect(() => {
    const unsubscribe = audioController.subscribeState((state) => {
      if (audioStateRef.current === 'UNLOCKING') return;
      audioStateRef.current = state;
      setAudioState(state);
    });
    return unsubscribe;
  }, [audioController]);

  useEffect(() => {
    audioProviderMounted.current = true;
    return () => {
      telemetryAbort.current?.abort();
      telemetryEpoch.current += 1;
      clearScheduledBatchStatuses();
      clearSelectionTelemetryTimer();
      announcedAudioCaps.current.clear();
      startAttempt.current += 1;
      audioProviderMounted.current = false;
      queueMicrotask(() => {
        if (!audioProviderMounted.current) audioController.dispose();
      });
    };
  }, [audioController, clearScheduledBatchStatuses, clearSelectionTelemetryTimer]);

  /**
   * Whether a section may be taken off the managed list.
   *
   * Fail closed on every uncertainty. With durable intent the server's rows
   * are the answer -- not this page's `active` list, which is empty on a page
   * that joined after the watches were armed -- and if those rows could not
   * be read at all, the honest answer is "not now" rather than a guess that
   * hides a running watch behind an empty list.
   */
  const isRemovable = useCallback((sectionKey: SectionKey): boolean => {
    if (intent === undefined) {
      return !activeRef.current.some((watch) => sameSection(watch.sectionKey, sectionKey));
    }
    if (intentStatusRef.current !== 'READY') return false;
    // A submission whose outcome is unknown is the same uncertainty in a
    // different place: the server may already have armed a watch this page's
    // snapshot knows nothing about, and removing the row would take away the
    // only thing that could ever stop it. Same authority, same reason: the
    // Remove pressed in the turn the submission went out must see it.
    if (isUncertain(sectionKey)) return false;
    const entry = findIntentEntry(intentSnapshotRef.current, sectionKey);
    if (entry === null) return true;
    // A tombstone whose teardown is still running, or that still names a live
    // watch, is not finished stopping.
    return entry.policy === null && !entry.stopping && entry.running === null;
  }, [intent, isUncertain]);

  /**
   * Persists selection snapshots through one latest-wins worker.
   *
   * A burst does not enqueue one database replacement per click: the first
   * write already in flight finishes, then the worker jumps directly to the
   * newest draft. On a terminal failure the desk returns to the last snapshot
   * the target actually confirmed. That confirmed base, rather than the
   * immediately preceding optimistic draft, is what prevents 40 rejected
   * writes from leaving 39 phantom rows on screen.
   */
  const persistSelection = useCallback((next: readonly SectionKey[]) => {
    desiredSelection.current = next;
    if (onSelectedChangeRef.current === undefined) {
      confirmedSelection.current = next;
      return;
    }
    if (selectionPersistenceRunning.current) return;
    selectionPersistenceRunning.current = true;
    void (async () => {
      try {
        while (!sameSelection(confirmedSelection.current, desiredSelection.current)) {
          const candidate = desiredSelection.current;
          const persist = onSelectedChangeRef.current;
          if (persist === undefined) {
            confirmedSelection.current = candidate;
            continue;
          }
          try {
            await persist(candidate);
            confirmedSelection.current = candidate;
          } catch (error) {
            if (audioProviderMounted.current) {
              addNotice(
                'SELECTION_SAVE_FAILED',
                'ALERT',
                undefined,
                error instanceof Error ? error.message : undefined,
              );
            }
            // A newer draft can replace a failed whole-snapshot write. Only
            // roll back when the failed candidate is still what the user sees.
            if (sameSelection(desiredSelection.current, candidate)) {
              const rollback = confirmedSelection.current;
              desiredSelection.current = rollback;
              selectedRef.current = rollback;
              telemetryEpoch.current += 1;
              telemetryAbort.current?.abort();
              if (audioProviderMounted.current) setSelected(rollback);
            }
          }
        }
      } finally {
        selectionPersistenceRunning.current = false;
      }
    })();
  }, [addNotice]);

  const select = useCallback((sectionKey: SectionKey) => {
    if (watchableTermsRef.current?.has(sectionKey.term) === false) {
      addNotice('TERM_OUT_OF_RANGE', 'ALERT', sectionKey);
      return;
    }
    if (selectedRef.current.some((value) => sameSection(value, sectionKey))) return;
    if (selectedRef.current.length >= selectionLimit) return;
    const next = [...selectedRef.current, sectionKey];
    selectedRef.current = next;
    setSelected(next);
    persistSelection(next);
  }, [addNotice, persistSelection, selectionLimit]);

  const updateWatchableTerms = useCallback((terms: readonly string[]) => {
    const next = new Set(terms);
    watchableTermsRef.current = next;
    setWatchableTerms(next);
  }, []);

  const remove = useCallback((sectionKey: SectionKey) => {
    // With durable intent this list is the ONLY place a watch can be stopped
    // from, and the server's rows -- not this page's view of what is running
    // -- decide whether removing a row would hide one. A page that joined
    // late has never seen a START frame, so its `active` list is empty while
    // the process is watching nine sections.
    if (intent !== undefined && !isRemovable(sectionKey)) {
      addNotice('SELECTION_BLOCKED', 'ALERT', sectionKey);
      return;
    }
    if (intent === undefined
      && activeRef.current.some((watch) => sameSection(watch.sectionKey, sectionKey))) return;
    // Taking a Section off the desk takes it out of the plan too: a page that
    // re-armed something the user removed would be watching a course they
    // have no control for.
    if (connectionIntents.current.delete(sectionIdentity(sectionKey))) bumpConnectionPlan();
    const next = selectedRef.current.filter((value) => !sameSection(value, sectionKey));
    selectedRef.current = next;
    telemetryEpoch.current += 1;
    telemetryAbort.current?.abort();
    setSelected(next);
    persistSelection(next);
  }, [addNotice, bumpConnectionPlan, intent, isRemovable, persistSelection]);

  const enableSound = useCallback(async () => {
    audioStateRef.current = 'UNLOCKING';
    setAudioState('UNLOCKING');
    let state: WatchAudioUnlockResult;
    try {
      state = await audioController.unlock();
    } catch {
      state = 'FAILED';
    }
    audioStateRef.current = state;
    setAudioState(state);
    if (state === 'READY') {
      mutedRef.current = false;
      setMutedState(false);
      if (continuousEpisodeIdsRef.current.length > 0) {
        startContinuousAudio(volumeRef.current, false);
      }
    }
    if (state === 'BLOCKED') addNotice('AUDIO_BLOCKED', 'ALERT');
    if (state === 'FAILED') addNotice('AUDIO_FAILED', 'ALERT');
    return state;
  }, [addNotice, audioController, startContinuousAudio]);

  const testSound = useCallback(async () => {
    const unlocked = await enableSound();
    if (unlocked !== 'READY') return unlocked;
    const outcome = audioController.preview(volumeRef.current);
    if (outcome === 'AUTOPLAY_BLOCKED') {
      audioStateRef.current = 'BLOCKED';
      setAudioState('BLOCKED');
      addNotice('AUDIO_BLOCKED', 'ALERT');
      return 'BLOCKED';
    }
    if (outcome === 'FAILED') {
      audioStateRef.current = 'FAILED';
      setAudioState('FAILED');
      addNotice('AUDIO_FAILED', 'ALERT');
      return 'FAILED';
    }
    return 'READY';
  }, [addNotice, audioController, enableSound]);

  const startSelected = useCallback(async (policy: WatchPolicyV1) => {
    if (startingRef.current) return;
    // FIRST, before anything is awaited. The browser only honours a
    // permission request while the user activation that triggered it is
    // still live, and an `await` -- even on a promise that is already
    // resolved -- ends it. Asked once: a browser that has answered stays
    // answered, and the in-app switch is what changes the user's mind after
    // that. The ANSWER is awaited later; only the ask has to be synchronous.
    if (notificationsEnabledRef.current) {
      void notificationPort.requestPermission().then(setNotificationPermission);
    }
    const watchableSelections = selectedRef.current.filter((sectionKey) =>
      watchableTermsRef.current?.has(sectionKey.term) !== false);
    // With durable intent, starting is a change to what the user WANTS
    // watched. The socket does not carry it: the server decides what is
    // running from the stored rows, so a page that also sent a START would
    // be asserting a second answer to the same question.
    if (intent !== undefined) {
      // ONE basis for the whole press, captured before anything is awaited.
      // Which Sections still need starting and what each of them is compared
      // against both come from it, so the batch acts on the screen the user
      // was looking at rather than on whatever the previous item produced.
      const basis = gestureBasis();
      if (basis === null) {
        await refreshIntent();
        return;
      }
      const wanted = watchableSelections.filter((sectionKey) =>
        canStartIntent(findIntentEntry(basis, sectionKey)));
      if (wanted.length === 0) return;
      startingRef.current = true;
      setStarting(true);
      try {
        if (audioStateRef.current !== 'READY') await enableSound();
        const stillWatchable = wanted.filter((sectionKey) =>
          watchableTermsRef.current?.has(sectionKey.term) !== false);
        if (stillWatchable.length === 0) return;
        await runIntentBatch(
          basis,
          stillWatchable.map((sectionKey) => ({ sectionKey, policy })),
        );
        // The submission can take seconds, and the user may have pressed
        // Disconnect while it was in flight. Connecting here would undo that
        // decision with work that was already running -- which is precisely
        // what the barrier exists to prevent.
        if (runtime.watch.state !== 'OPEN' && runtime.watch.recovery.phase === 'IDLE') {
          runtime.watch.connect();
        }
      } finally {
        startingRef.current = false;
        setStarting(false);
      }
      return;
    }
    const inactive = watchableSelections.filter((sectionKey) =>
      !activeRef.current.some((watch) => sameSection(watch.sectionKey, sectionKey))
      && !pendingRef.current.some((pendingKey) => sameSection(pendingKey, sectionKey)));
    if (inactive.length === 0) return;
    const attempt = startAttempt.current + 1;
    startAttempt.current = attempt;
    startingRef.current = true;
    setStarting(true);
    const items = inactive.map((sectionKey) => ({ sectionKey, policy }));
    // The press is what puts a Section in this page's plan. It stays there
    // across an unexpected close, and comes out only when the user stops it,
    // removes it, or the server says the watch ended.
    for (const item of items) {
      connectionIntents.current.set(sectionIdentity(item.sectionKey), item);
    }
    bumpConnectionPlan();
    for (const item of items) pendingPolicies.current.set(sectionIdentity(item.sectionKey), policy);
    pendingRef.current = inactive;
    setPending(inactive);
    try {
      if (audioStateRef.current !== 'READY') await enableSound();
      if (startAttempt.current !== attempt) return;
      queuedStart.current = items;
      if (runtime.watch.state === 'OPEN') sendQueuedStart();
      else runtime.watch.connect();
    } catch (error) {
      queuedStart.current = null;
      for (const item of items) pendingPolicies.current.delete(sectionIdentity(item.sectionKey));
      pendingRef.current = [];
      setPending([]);
      addNotice('COMMAND_FAILED', 'ALERT', undefined, error instanceof Error ? error.message : undefined);
    } finally {
      if (startAttempt.current === attempt) {
        startingRef.current = false;
        setStarting(false);
      }
    }
  }, [
    addNotice,
    bumpConnectionPlan,
    enableSound,
    gestureBasis,
    intent,
    notificationPort,
    refreshIntent,
    runIntentBatch,
    runtime,
    sendQueuedStart,
  ]);

  /** Stops watching one section the page is currently showing as watched. */
  const stopSection = useCallback((sectionKey: SectionKey) => {
    if (intent === undefined) return false;
    void submitIntent(sectionKey, null);
    return true;
  }, [intent, submitIntent]);

  const stop = useCallback((watch: ActiveWatchView) => {
    if (stopSection(watch.sectionKey)) return;
    // An explicit stop leaves the plan. A watch the user stopped must not
    // come back because the connection did.
    if (connectionIntents.current.delete(sectionIdentity(watch.sectionKey))) bumpConnectionPlan();
    send({ type: 'STOP_WATCH', watch: { activeWatchId: watch.activeWatchId, sectionKey: watch.sectionKey } });
  }, [bumpConnectionPlan, send, stopSection]);

  const updatePolicy = useCallback((watch: ActiveWatchView, policy: WatchPolicyV1) => {
    if (intent !== undefined) {
      void submitIntent(watch.sectionKey, policy);
      return;
    }
    if (send({
      type: 'UPDATE_POLICY',
      watch: { activeWatchId: watch.activeWatchId, sectionKey: watch.sectionKey },
      policy,
    })) {
      announcedAudioCaps.current.delete(watch.activeWatchId);
      // The plan holds what to re-arm WITH, so a policy the user changed has
      // to move with it -- otherwise a reconnect restores the old one.
      const identity = sectionIdentity(watch.sectionKey);
      if (connectionIntents.current.has(identity)) {
        connectionIntents.current.set(identity, { sectionKey: watch.sectionKey, policy });
        bumpConnectionPlan();
      }
      // `active` deliberately keeps the policy the START was accepted under.
      // This protocol has no answer to an UPDATE_POLICY -- the frame leaving
      // the socket is the last thing this page learns about it -- so writing
      // the request in here would make the readiness comparison compare the
      // page against itself and pass by construction.
    }
  }, [bumpConnectionPlan, intent, send, submitIntent]);

  const acknowledge = useCallback((episode: OpenEpisodeV1) => {
    send({
      type: 'ACKNOWLEDGE_EPISODE',
      episode: {
        activeWatchId: episode.activeWatchId,
        episodeId: episode.episodeId,
        sectionKey: episode.sectionKey,
      },
    });
  }, [send]);

  const acknowledgeAll = useCallback(() => {
    send({ type: 'ACKNOWLEDGE_ALL_EPISODES' });
  }, [send]);

  const resume = useCallback((episode: OpenEpisodeV1) => {
    send({
      type: 'RESUME_TIMED_OUT_EPISODE',
      episode: {
        activeWatchId: episode.activeWatchId,
        episodeId: episode.episodeId,
        sectionKey: episode.sectionKey,
      },
    });
  }, [send]);

  const resetAudibleCount = useCallback((watch: ActiveWatchView) => {
    if (send({
      type: 'RESET_AUDIBLE_COUNT',
      watch: { activeWatchId: watch.activeWatchId, sectionKey: watch.sectionKey },
    })) announcedAudioCaps.current.delete(watch.activeWatchId);
  }, [send]);

  const dismissAlert = useCallback((alert: WatchAlertV1) => {
    send({
      type: 'DISMISS_ALERT',
      alert: {
        activeWatchId: alert.episode.activeWatchId,
        alertId: alert.alertId,
        episodeId: alert.episode.episodeId,
        sectionKey: alert.episode.sectionKey,
      },
    });
    setAlerts((current) => current.filter((value) => value.alertId !== alert.alertId));
  }, [send]);

  const disconnect = useCallback(() => runtime.watch.disconnect(), [runtime]);
  /**
   * The user asking for the connection back.
   *
   * Deliberately the only thing in this provider that calls `connect()` on a
   * page whose user disconnected. Everything else -- effects, renders,
   * recovery -- is forbidden from lifting that barrier.
   */
  const reconnect = useCallback(() => {
    outageSince.current = null;
    outageAnnounced.current = false;
    notificationLedger.current.clearOutage();
    runtime.watch.connect();
  }, [runtime]);
  const consumeNotification = useCallback((id: number): WatchNotificationRequest | null => {
    const request = notificationQueue.find((candidate) => candidate.id === id) ?? null;
    if (request !== null) {
      setNotificationQueue((current) => current.filter((candidate) => candidate.id !== id));
    }
    return request;
  }, [notificationQueue]);
  /**
   * Asks the browser for notification permission from a user gesture.
   *
   * The recovery control behind a DEGRADED "hidden with no fallback": the
   * user pressing it IS the activation the browser requires.
   */
  const requestNotificationPermission = useCallback(() => {
    void notificationPort.requestPermission().then(setNotificationPermission);
  }, [notificationPort]);
  const setNotificationsEnabled = useCallback((enabled: boolean) => {
    notificationsEnabledRef.current = enabled;
    setNotificationsEnabledState(enabled);
    onNotificationsEnabledChange?.(enabled);
    // Turning them off drops what was queued: the user has just said they do
    // not want to be told, and posting a backlog after that is the surface
    // ignoring an instruction it was given.
    if (!enabled) setNotificationQueue([]);
    if (enabled) setNotificationPermission(notificationPort.permission);
  }, [notificationPort, onNotificationsEnabledChange]);
  const setMuted = useCallback((next: boolean) => {
    mutedRef.current = next;
    setMutedState(next);
    if (next) {
      audioController.stopContinuous();
    } else if (continuousEpisodeIdsRef.current.length > 0) {
      startContinuousAudio(volumeRef.current, false);
    }
  }, [audioController, startContinuousAudio]);
  const setVolume = useCallback((next: number) => {
    const normalized = Math.min(100, Math.max(0, next));
    volumeRef.current = normalized;
    setVolumeState(normalized);
    onVolumeChange?.(normalized);
    if (continuousEpisodeIdsRef.current.length > 0) {
      startContinuousAudio(normalized, mutedRef.current);
    }
  }, [onVolumeChange, startContinuousAudio]);

  /**
   * Re-reads every relevant Section and batch status.
   *
   * `automatic` says nobody asked: the page is doing this on its own because
   * a freshness window closed or the socket dropped. On such a pass a
   * resource whose last answer was a NON-RETRYABLE refusal (a 4xx that is
   * not a timeout or a rate limit) is left alone -- the same request would
   * draw the same refusal, and a timer that keeps sending it is a log full
   * of noise and a card that flickers. Its error stays on the desk until the
   * selection changes or the user asks explicitly, which are the only two
   * things that make the question worth asking again. A 5xx keeps being
   * retried: an outage is exactly what the timer is for.
   */
  const refreshTelemetryWith = useCallback(async (automatic: boolean) => {
    clearSelectionTelemetryTimer();
    telemetryAbort.current?.abort();
    const epoch = telemetryEpoch.current;
    // Every relevant batch is being read now; a read scheduled for a burst
    // that arrived earlier, or queued behind a read this pass supersedes,
    // would only repeat the question.
    clearScheduledBatchStatuses();
    const keys = [...selectedRef.current];
    for (const watch of activeRef.current) {
      if (!keys.some((key) => sameSection(key, watch.sectionKey))) keys.push(watch.sectionKey);
    }
    for (const section of authorityTelemetryRef.current) {
      if (!keys.some((key) => sameSection(key, section))) keys.push(section);
    }
    if (keys.length === 0) {
      setBatchStatuses([]);
      setSectionStatuses([]);
      telemetryResourcesRef.current = [];
      setTelemetryResources([]);
      setTelemetryLoading(false);
      return;
    }
    const abort = new AbortController();
    telemetryAbort.current = abort;
    setTelemetryLoading(true);
    // Project every key to a pure `{term, campus}` while de-duplicating: a
    // Section key is a batch key plus an `index`, and the server refuses a
    // batch key that carries one.
    const batches: TermCampusKey[] = [];
    for (const key of keys) {
      if (!batches.some((batch) => sameBatch(batch, key))) batches.push(batchOf(key));
    }
    const held = (resourceKey: string): boolean => automatic
      && telemetryResourcesRef.current.some((resource) =>
        resource.key === resourceKey && resource.error?.retryable === false);
    const requestedSections = keys.filter((sectionKey) =>
      !held(sectionTelemetryFailureKey(sectionKey)));
    const requestedBatches = batches.filter((batch) => !held(batchTelemetryFailureKey(batch)));
    // Every ticket is booked before anything is sent, so a read another path
    // issues while this pass is out is ordered against all of these.
    const sectionTickets = requestedSections.map((sectionKey) => ({
      sectionKey,
      revision: beginTelemetryRead(telemetryReads.current, sectionTelemetryFailureKey(sectionKey)),
    }));
    const batchTickets = requestedBatches.map((batch) => ({
      batch,
      revision: beginTelemetryRead(telemetryReads.current, batchTelemetryFailureKey(batch)),
    }));
    const relevantSections = new Set(keys.map(sectionIdentity));
    const relevantBatches = new Set(batches.map(batchIdentity));
    const relevantResourceKeys = new Set([
      ...keys.map((sectionKey) => sectionTelemetryFailureKey(sectionKey)),
      ...batches.map((batch) => batchTelemetryFailureKey(batch)),
    ]);
    setTelemetryResources((current) => {
      const retained = current.filter((resource) => relevantResourceKeys.has(resource.key));
      let next: readonly WatchTelemetryResourceState[] = retained;
      for (const sectionKey of requestedSections) {
        const target = sectionTelemetryTarget(sectionKey);
        const existing = next.find((resource) => resource.key === target.key) ?? target;
        next = replaceByIdentity(next, { ...existing, loading: true }, (resource) => resource.key);
      }
      for (const batch of requestedBatches) {
        const target = batchTelemetryTarget(batch);
        const existing = next.find((resource) => resource.key === target.key) ?? target;
        next = replaceByIdentity(next, { ...existing, loading: true }, (resource) => resource.key);
      }
      telemetryResourcesRef.current = next;
      return next;
    });
    // What this pass no longer asks about does not stay on the desk.
    setSectionStatuses((current) => current.filter((status) =>
      relevantSections.has(sectionIdentity(status.sectionKey))));
    setBatchStatuses((current) => current.filter((status) =>
      relevantBatches.has(batchIdentity(status.batch))));
    const openBatchStatus = runtime.product.openBatchStatus?.bind(runtime.product);
    if (openBatchStatus === undefined) {
      // Compatibility with a previous server. The selection trigger is still
      // debounced, so this is O(N) once per settled gesture rather than the
      // former 1+...+N storm. Current servers take the batched branch below.
      await Promise.all([
        ...sectionTickets.map(async ({ sectionKey, revision }) => {
          const answer = await readTelemetry(
            () => runtime.product.openSectionStatus(
              { contractVersion: 1, sectionKey },
              abort.signal,
            ),
            normalizeSectionStatus,
          );
          applySectionRead(sectionKey, revision, epoch, answer, abort.signal.aborted);
        }),
        ...batchTickets.map(async ({ batch, revision }) => {
          const answer = await readTelemetry(
            () => runtime.product.openStatus({ contractVersion: 1, batch }, abort.signal),
            normalizeBatchStatus,
          );
          applyBatchRead(batch, revision, epoch, answer, abort.signal.aborted);
          if (abort.signal.aborted || telemetryEpoch.current !== epoch) return;
          if (batchStatusFollowUps.current.delete(batchIdentity(batch))
            && isBatchRelevant(batch)) {
            void loadBatchStatus(batch);
          }
        }),
      ]);
    } else {
      // Current server: one HTTP request and one full projection per target.
      // Requests are deliberately sequential. The projection holds the
      // operational-store mutex, so browser-side parallelism cannot make it
      // finish sooner and merely parks `/service/status` behind a convoy.
      const sectionsByBatch = new Map<string, typeof sectionTickets>();
      for (const ticket of sectionTickets) {
        const identity = batchIdentity(ticket.sectionKey);
        const current = sectionsByBatch.get(identity) ?? [];
        sectionsByBatch.set(identity, [...current, ticket]);
      }
      const batchByIdentity = new Map(batchTickets.map((ticket) => [
        batchIdentity(ticket.batch),
        ticket,
      ]));

      for (const [identity, tickets] of sectionsByBatch) {
        const batch = batchOf(tickets[0]!.sectionKey);
        const batchTicket = batchByIdentity.get(identity);
        batchByIdentity.delete(identity);
        const answer: TelemetryAnswer<OpenBatchStatusV1> = abort.signal.aborted
          ? { kind: 'FAILED', error: new Error('Telemetry request superseded') }
          : await readTelemetry(
            () => openBatchStatus({
              contractVersion: 1,
              batch,
              sectionKeys: tickets.map(({ sectionKey }) => sectionKey),
            }, abort.signal),
            normalizeOpenBatchStatus,
          );
        if (batchTicket !== undefined) {
          applyBatchRead(
            batch,
            batchTicket.revision,
            epoch,
            answer.kind === 'ANSWERED'
              ? { kind: 'ANSWERED', status: answer.status.refresh }
              : answer,
            abort.signal.aborted,
          );
        }
        const answeredSections = answer.kind === 'ANSWERED'
          ? new Map(answer.status.sections.map((status) => [
            sectionIdentity(status.sectionKey),
            status,
          ]))
          : null;
        for (const ticket of tickets) {
          const status = answeredSections?.get(sectionIdentity(ticket.sectionKey));
          const sectionAnswer: TelemetryAnswer<OpenSectionStatusV1> = answer.kind === 'FAILED'
            ? answer
            : status === undefined
              // Omission is the batch route's item-level equivalent of the
              // legacy Section route's 404: the saved identity is no longer
              // published. Keep its valid peers and do not auto-retry this
              // immutable question on every freshness timer.
              ? { kind: 'FAILED', error: new ProductClientError(404, null) }
              : { kind: 'ANSWERED', status };
          applySectionRead(
            ticket.sectionKey,
            ticket.revision,
            epoch,
            sectionAnswer,
            abort.signal.aborted,
          );
        }
        if (!abort.signal.aborted
          && telemetryEpoch.current === epoch
          && batchStatusFollowUps.current.delete(identity)
          && isBatchRelevant(batch)) {
          void loadBatchStatus(batch);
        }
      }

      // A non-retryable Section resource may be held while the batch card is
      // explicitly refreshed. Such a batch has no Section payload to send,
      // so retain the narrow legacy target read for that exceptional case.
      for (const { batch, revision } of batchByIdentity.values()) {
        const answer = abort.signal.aborted
          ? { kind: 'FAILED' as const, error: new Error('Telemetry request superseded') }
          : await readTelemetry(
            () => runtime.product.openStatus({ contractVersion: 1, batch }, abort.signal),
            normalizeBatchStatus,
          );
        applyBatchRead(batch, revision, epoch, answer, abort.signal.aborted);
      }
    }
    // Only the pass the desk is still waiting on may say the desk is done.
    // A pass a newer one took over from leaves that to its successor -- but
    // one that nothing replaced has to put the flag down however it ended.
    // Reading `aborted` instead is what leaves the desk saying "reading" for
    // ever after a gesture that cancels a pass without starting another: a
    // Remove of a Section the pass was not reading for aborts it and leaves
    // the selection -- and therefore the effect that would start the next
    // one -- exactly as it was.
    if (telemetryAbort.current === abort) setTelemetryLoading(false);
  }, [
    applyBatchRead,
    applySectionRead,
    clearScheduledBatchStatuses,
    clearSelectionTelemetryTimer,
    isBatchRelevant,
    loadBatchStatus,
    runtime,
  ]);

  const refreshTelemetry = useCallback(
    () => refreshTelemetryWith(false),
    [refreshTelemetryWith],
  );

  const retryTelemetryResource = useCallback(async (key: string) => {
    const resource = telemetryResourcesRef.current.find((candidate) => candidate.key === key);
    if (resource === undefined || resource.loading) return;
    if (resource.kind === 'SECTION' && resource.sectionKey !== null) {
      await loadSectionStatus(resource.sectionKey);
      return;
    }
    if (resource.kind === 'BATCH' && resource.batch !== null) {
      await loadBatchStatus(resource.batch);
    }
  }, [loadBatchStatus, loadSectionStatus]);

  /**
   * How many Sections the user wants watched, and how many are truly armed.
   *
   * Derived from the SAME projection the desk renders -- the disproved
   * snapshot on a target with durable intent, this page's own plan on one
   * without. Deriving it a second way is how a badge and a row end up
   * disagreeing about the same watch, and the whole point of this surface is
   * that they cannot.
   */
  const watchCoverage = useMemo<{ readonly wanted: number; readonly armed: number }>(() => {
    if (intent === undefined) {
      const wanted = connectionIntents.current.size;
      if (wanted === 0) return { wanted: 0, armed: 0 };
      const armed = [...connectionIntents.current.values()].filter((item) =>
        effectiveActive.some((watch) =>
          sameSection(watch.sectionKey, item.sectionKey) && samePolicy(watch.policy, item.policy))).length;
      return { wanted, armed };
    }
    // The page could not read the authority. Whatever the last trusted read
    // named may still be running, and answering "nothing is being watched"
    // about it is the same comfortable lie as answering "everything is fine":
    // the desk keeps those rows precisely because they cannot be dismissed.
    if (disprovedSnapshot === null) return { wanted: intentSaved.length, armed: 0 };
    const wantedEntries = disprovedSnapshot.entries.filter((entry) => entry.policy !== null);
    const armed = wantedEntries.filter((entry) =>
      watchIntentState(disprovedSnapshot, entry) === 'WATCHING').length;
    // A submission whose outcome is unknown counts as wanted even when the
    // snapshot has never heard of the Section. A START whose answer was lost
    // may have armed a watch this page cannot see -- or may have armed
    // nothing at all -- and until one of those is settled the page is not in
    // a position to promise anything.
    const known = new Set(wantedEntries.map((entry) => sectionIdentity(entry.section)));
    const unsettled = uncertain.filter((section) => !known.has(sectionIdentity(section))).length;
    return { wanted: wantedEntries.length + unsettled, armed };
  }, [connectionPlanRevision, disprovedSnapshot, effectiveActive, intent, intentSaved, uncertain]);

  // Computed on EVERY render rather than memoised. The comparison is a
  // subtraction, and doing it here is what makes an expired heartbeat expire:
  // a memo keyed on the last event would answer with the clock as it was when
  // that event happened, which in a throttled tab can be minutes ago.
  // `contactEvaluatedAt` is only what guarantees a render eventually happens.
  const hasContact = watchCoverage.wanted > 0 && lastContactAt !== null;
  const contactFresh = hasContact && isWatchContactFresh(lastContactAt, Math.max(now(), contactEvaluatedAt));
  const readiness = useMemo<WatchReadinessState>(() => evaluateWatchReadiness({
    wanted: watchCoverage.wanted,
    armed: watchCoverage.armed,
    connectionOpen: connection === 'OPEN',
    recovery: recovery.phase,
    // The cutoff invalidates AUTHORITY answers, and only a target with a
    // durable authority has any. On a page whose watches live and die with
    // its own socket, the evidence is the START result on the connection that
    // is open now -- which a close already cleared. Feeding the cutoff in
    // there would latch the page yellow for good: nothing on that target ever
    // lifts it.
    connectionCutoff: intent !== undefined && socketCutoff,
    hasContact,
    contactFresh,
    intentUnreadable: intent !== undefined && intentStatus !== 'READY' && intentStatus !== 'DISABLED',
    audio: audioState === 'MUTED' ? null : audioState,
    muted,
    volume,
    pageVisible,
    notificationPermission,
    notificationsEnabled,
  }), [
    audioState,
    connection,
    contactFresh,
    intent,
    intentStatus,
    hasContact,
    muted,
    notificationPermission,
    notificationsEnabled,
    pageVisible,
    recovery,
    socketCutoff,
    volume,
    watchCoverage,
  ]);

  /**
   * Expires the heartbeat claim even when nothing else happens.
   *
   * Without this the page keeps whatever it last rendered: a server that
   * stops answering while its TCP connection stays up produces no event at
   * all, and a page that only re-derived on events would hold a green light
   * over it indefinitely. The re-evaluation reads the clock again, so a timer
   * a hidden tab delayed still yields the truthful answer when it lands.
   */
  useEffect(() => {
    const expiry = nextReadinessExpiry(lastContactAt);
    if (expiry === null) return undefined;
    const delay = Math.min(
      MAX_BROWSER_TIMEOUT_MILLISECONDS,
      Math.max(0, expiry - now() + 1),
    );
    const timer = globalThis.setTimeout(() => setContactEvaluatedAt(now()), delay);
    return () => globalThis.clearTimeout(timer);
  }, [lastContactAt, now]);

  /**
   * Tells the user when recovery has been failing long enough to matter.
   *
   * Two minutes is the approved grace: shorter and every lift-the-lid blip
   * becomes a notification, longer and a page that stopped watching hours ago
   * never says so.
   */
  useEffect(() => {
    const since = outageSince.current;
    if (since === null || recovery.phase === 'IDLE' || recovery.phase === 'STOPPED_BY_USER') {
      return undefined;
    }
    const due = since + WATCH_RECOVERY_NOTIFICATION_GRACE_MILLISECONDS;
    // Deliverability is decided BEFORE the ledger is asked. The ledger
    // remembers what it has already said, and a request it hands out is spent
    // -- so consuming one the page cannot post would mean the user who grants
    // permission a minute later is never told about the outage they are still
    // in.
    const announce = () => {
      if (!canNotify()) return;
      queueNotification(notificationLedger.current.requestOutage(
        since,
        now(),
        WATCH_RECOVERY_NOTIFICATION_GRACE_MILLISECONDS,
      ));
    };
    if (now() >= due) {
      announce();
      return undefined;
    }
    const timer = globalThis.setTimeout(announce, Math.min(
      MAX_BROWSER_TIMEOUT_MILLISECONDS,
      Math.max(0, due - now()),
    ));
    return () => globalThis.clearTimeout(timer);
  }, [canNotify, now, queueNotification, recovery]);

  const nextFreshnessExpiry = useMemo(() => {
    const now = Date.now();
    const expiries = [...sectionStatuses, ...batchStatuses]
      .map((status) => futureFreshnessExpiry(status.freshness, now))
      .filter((expiry): expiry is number => expiry !== null);
    return expiries.length === 0 ? null : Math.min(...expiries);
  }, [batchStatuses, sectionStatuses]);

  useEffect(() => {
    if (nextFreshnessExpiry === null) return undefined;
    let cancelled = false;
    let timer: ReturnType<typeof globalThis.setTimeout> | null = null;
    const schedule = () => {
      const delay = Math.min(
        MAX_BROWSER_TIMEOUT_MILLISECONDS,
        Math.max(0, nextFreshnessExpiry - Date.now() + 1),
      );
      timer = globalThis.setTimeout(() => {
        if (cancelled) return;
        const now = Date.now();
        if (now <= nextFreshnessExpiry) {
          schedule();
          return;
        }
        setSectionStatuses((current) => current.map((status) => normalizeSectionStatus(status, now)));
        setBatchStatuses((current) => current.map((status) => normalizeBatchStatus(status, now)));
        void refreshTelemetryWith(true);
      }, delay);
    };
    schedule();
    return () => {
      cancelled = true;
      if (timer !== null) globalThis.clearTimeout(timer);
    };
  }, [nextFreshnessExpiry, refreshTelemetryWith]);

  const telemetryKey = useMemo(() => {
    const identities = new Set(selected.map(sectionIdentity));
    for (const watch of effectiveActive) identities.add(sectionIdentity(watch.sectionKey));
    for (const section of authorityTelemetryIdentities) identities.add(sectionIdentity(section));
    return [...identities].sort().join('|');
  }, [authorityTelemetryIdentities, effectiveActive, selected]);
  useEffect(() => {
    clearSelectionTelemetryTimer();
    telemetryAbort.current?.abort();
    telemetryEpoch.current += 1;
    if (telemetryKey.length === 0) {
      setBatchStatuses([]);
      setSectionStatuses([]);
      telemetryResourcesRef.current = [];
      setTelemetryResources([]);
      setTelemetryLoading(false);
      return;
    }
    selectionTelemetryTimer.current = globalThis.setTimeout(() => {
      selectionTelemetryTimer.current = null;
      void refreshTelemetry();
    }, SELECTION_TELEMETRY_DEBOUNCE_MILLISECONDS);
    return clearSelectionTelemetryTimer;
  }, [clearSelectionTelemetryTimer, refreshTelemetry, telemetryKey]);

  useEffect(() => {
    if ((connection === 'CLOSED' || connection === 'ERROR')
      && (selectedRef.current.length > 0
        || activeRef.current.length > 0
        || authorityTelemetryRef.current.length > 0)) {
      void refreshTelemetryWith(true);
    }
  }, [connection, refreshTelemetryWith]);

  const value = useMemo<LiveWatchValue>(() => ({
    intentText,
    selected,
    maximumSelectedSections: selectionLimit,
    pending,
    active: effectiveActive,
    observations,
    episodes,
    alerts,
    notices,
    connection,
    recovery,
    readiness,
    notifications: notificationQueue,
    notificationPermission,
    notificationsEnabled,
    notificationPort,
    audioState,
    muted,
    volume,
    continuousEpisodeIds,
    batchStatuses,
    sectionStatuses,
    telemetryResources,
    telemetryLoading,
    starting,
    intentStatus,
    intent: intentSnapshot,
    intentSaved,
    // Derived from the DISPROVED view, so a section this page has been told
    // stopped cannot read back as `WATCHING` while a re-read is in flight.
    intentStateFor: (sectionKey) => {
      if (disprovedSnapshot === null) return null;
      const entry = findIntentEntry(disprovedSnapshot, sectionKey);
      return entry === null ? 'NOT_WATCHING' : watchIntentState(disprovedSnapshot, entry);
    },
    setSectionIntent: submitIntent,
    setSectionIntentBatch: submitIntentBatch,
    refreshIntent,
    isSelected: (sectionKey) => selected.some((value) => sameSection(value, sectionKey)),
    isActive: (sectionKey) =>
      effectiveActive.some((watch) => sameSection(watch.sectionKey, sectionKey)),
    isRemovable,
    isWatchable: (sectionKey) => watchableTerms?.has(sectionKey.term) !== false,
    updateWatchableTerms,
    select,
    remove,
    startSelected,
    stop,
    updatePolicy,
    acknowledge,
    acknowledgeAll,
    resume,
    resetAudibleCount,
    dismissAlert,
    dismissNotice: (id) => setNotices((current) => current.filter((notice) => notice.id !== id)),
    disconnect,
    reconnect,
    consumeNotification,
    setNotificationsEnabled,
    requestNotificationPermission,
    enableSound,
    testSound,
    setMuted,
    setVolume,
    refreshTelemetry,
    retryTelemetryResource,
  }), [
    acknowledge,
    acknowledgeAll,
    effectiveActive,
    isRemovable,
    intentText,
    alerts,
    audioState,
    batchStatuses,
    connection,
    consumeNotification,
    continuousEpisodeIds,
    disconnect,
    dismissAlert,
    enableSound,
    notificationPermission,
    notificationPort,
    notificationQueue,
    notificationsEnabled,
    readiness,
    requestNotificationPermission,
    reconnect,
    recovery,
    setNotificationsEnabled,
    disprovedSnapshot,
    episodes,
    intentSaved,
    intentSnapshot,
    intentStatus,
    muted,
    notices,
    refreshIntent,
    submitIntent,
    submitIntentBatch,
    observations,
    pending,
    refreshTelemetry,
    remove,
    resetAudibleCount,
    retryTelemetryResource,
    resume,
    sectionStatuses,
    select,
    selected,
    selectionLimit,
    setMuted,
    setVolume,
    startSelected,
    stop,
    telemetryLoading,
    telemetryResources,
    testSound,
    updatePolicy,
    updateWatchableTerms,
    volume,
    watchableTerms,
    starting,
  ]);

  return <LiveWatchContext.Provider value={value}>{children}</LiveWatchContext.Provider>;
}

export function useLiveWatch(): LiveWatchValue {
  const value = useContext(LiveWatchContext);
  if (value === null) throw new Error('useLiveWatch must be used within LiveWatchProvider');
  return value;
}

export function useLiveWatchOptional(): LiveWatchValue | null {
  return useContext(LiveWatchContext);
}
