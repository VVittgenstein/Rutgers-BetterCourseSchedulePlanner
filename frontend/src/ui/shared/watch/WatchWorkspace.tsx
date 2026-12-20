import { useEffect, useMemo, useState, type ReactNode } from 'react';

import { ActionButton, Metric, StatusSignal } from '../design-system';
import {
  circuitStateMessageKeys,
  deterministicTermLabel,
  watchReasonText,
  startReasons,
  episodeStateMessageKeys,
  freshnessMessageKeys,
  openStateMessageKeys,
  openUncertaintyMessageKeys,
  refreshClassificationMessageKeys,
  schedulerLaneMessageKeys,
  watchNotificationMessageKeys,
} from '../i18n/presenter';
import { useBcspI18n, type BcspI18nRuntime } from '../i18n/runtime';
import type {
  OpenCounterSnapshotV1,
  OpenRefreshStatusV1,
  OpenSectionStatusV1,
  SectionKey,
  WatchPolicyV1,
} from '../product';
import { RouterLink, sectionHref } from '../routing';
import { awaitingStop, canStartIntent, findIntentEntry, samePolicy } from './intent';
import { intentStateMessageKeys } from './intentLabels';
import {
  DEFAULT_WATCH_POLICY,
  useLiveWatch,
  type ActiveWatchView,
  type WatchTelemetryResourceState,
} from './LiveWatchProvider';

function sectionLabel(sectionKey: SectionKey): string {
  return `${sectionKey.index} / ${sectionKey.term} / ${sectionKey.campus}`;
}

function connectionLabel(
  state: string,
  activeCount: number,
  muted: boolean,
  i18n: BcspI18nRuntime,
): string {
  switch (state) {
    case 'CONNECTING': return i18n.t('watch.connection.connecting');
    case 'OPEN': {
      if (activeCount === 0) return i18n.t('watch.connection.open');
      const key = activeCount === 1
        ? muted ? 'watch.connection.watching_one_muted' : 'watch.connection.watching_one'
        : muted ? 'watch.connection.watching_muted' : 'watch.connection.watching';
      return i18n.t(key, { count: i18n.formatNumber(activeCount) });
    }
    case 'CLOSED': return i18n.t('watch.connection.closed');
    case 'ERROR': return i18n.t('watch.connection.error');
    default: return i18n.t('watch.connection.idle');
  }
}

function audioLabel(state: string, i18n: BcspI18nRuntime): string {
  switch (state) {
    case 'UNLOCKING': return i18n.t('audio.state.unlocking');
    case 'READY': return i18n.t('audio.state.ready');
    case 'BLOCKED': return i18n.t('audio.state.blocked');
    case 'FAILED': return i18n.t('audio.state.failed');
    default: return i18n.t('audio.state.muted');
  }
}

function formatTime(
  value: string | null,
  format: (value: number) => string,
  i18n: BcspI18nRuntime,
): string {
  if (value === null) return i18n.t('common.not_observed');
  const timestamp = Date.parse(value);
  return Number.isFinite(timestamp) ? format(timestamp) : i18n.t('common.invalid_timestamp');
}

function Fact({ label, value }: { readonly label: string; readonly value: ReactNode }) {
  return (
    <div className="watch-telemetry__fact">
      <dt>{label}</dt>
      <dd>{value}</dd>
    </div>
  );
}

function countsLabel(
  snapshot: OpenCounterSnapshotV1,
  scope: 'RUN' | 'TODAY',
  i18n: BcspI18nRuntime,
): string {
  const counts = scope === 'RUN' ? snapshot.runCounts : snapshot.todayCounts;
  if (counts === undefined) return i18n.t('common.not_exposed');
  return i18n.t('watch.counter_summary', {
    attempted: i18n.formatNumber(counts.attempted),
    empty: i18n.formatNumber(counts.empty),
    failed: i18n.formatNumber(counts.failed),
    succeeded: i18n.formatNumber(counts.succeeded),
  });
}

function FreshnessBadge({ state }: { readonly state: string }) {
  const { t } = useBcspI18n();
  const key = state === 'FRESH' || state === 'STALE' || state === 'UNKNOWN'
    ? freshnessMessageKeys[state]
    : undefined;
  return <span className="watch-workspace__badge" data-state={state}>{key === undefined ? state : t(key)}</span>;
}

function BatchTelemetry({ status }: { readonly status: OpenRefreshStatusV1 }) {
  const i18n = useBcspI18n();
  const format = (value: number) => i18n.formatDate(value, { dateStyle: 'medium', timeStyle: 'medium' });
  const actual = status.scheduler.actualStartToStartIntervalMilliseconds;
  return (
    <article className="watch-telemetry__batch" data-freshness={status.freshness.state}>
      <header className="watch-telemetry__batch-head">
        <div>
          <p className="watch-workspace__kicker">{i18n.t('watch.telemetry.open_batch')}</p>
          <h4>{status.batch.term} / {status.batch.campus}</h4>
        </div>
        <FreshnessBadge state={status.freshness.state} />
      </header>
      <dl className="watch-telemetry__facts">
        <Fact label={i18n.t('watch.telemetry.last_attempt')} value={status.latestAttempt === null
          ? i18n.t('common.never_attempted')
          : `${i18n.t(refreshClassificationMessageKeys[status.latestAttempt.classification])} · ${formatTime(status.latestAttempt.completedAt, format, i18n)}`} />
        <Fact label={i18n.t('watch.telemetry.last_valid')} value={formatTime(status.lastValidObservation?.observedAt ?? null, format, i18n)} />
        <Fact label={i18n.t('watch.telemetry.requested_general')} value={`${status.scheduler.requestedGeneralIntervalSeconds}s`} />
        <Fact label={i18n.t('watch.telemetry.requested_effective')} value={`${status.scheduler.requestedEffectiveIntervalSeconds}s · ${i18n.t(schedulerLaneMessageKeys[status.scheduler.lane])}`} />
        <Fact label={i18n.t('watch.telemetry.actual_interval')} value={actual === null ? i18n.t('common.not_measured') : `${(actual / 1000).toFixed(2)}s`} />
        <Fact label={i18n.t('watch.telemetry.scheduler_lag')} value={`${status.scheduler.schedulerLagMilliseconds}ms`} />
        <Fact label={i18n.t('watch.telemetry.circuit')} value={`${i18n.t(circuitStateMessageKeys[status.circuit.state])}${status.circuit.reason === null ? '' : ` · ${status.circuit.reason}`}`} />
        <Fact label={i18n.t('watch.telemetry.circuit_retry')} value={formatTime(status.circuit.retryAt, format, i18n)} />
        <Fact label={i18n.t('watch.telemetry.run_counters')} value={countsLabel(status.counterSnapshot, 'RUN', i18n)} />
        <Fact label={i18n.t('watch.telemetry.rutgers_day', { date: status.counterSnapshot.rutgersDay })} value={countsLabel(status.counterSnapshot, 'TODAY', i18n)} />
        <Fact label={i18n.t('watch.telemetry.lkg_age')} value={status.freshness.lastKnownGoodAgeSeconds === null
          ? i18n.t('common.unknown')
          : `${status.freshness.lastKnownGoodAgeSeconds}s`} />
        <Fact label={i18n.t('watch.telemetry.uncertainty')} value={status.freshness.uncertainty === null
          ? i18n.t('common.none')
          : i18n.t(openUncertaintyMessageKeys[status.freshness.uncertainty])} />
      </dl>
    </article>
  );
}

function SectionTelemetry({ status }: { readonly status: OpenSectionStatusV1 }) {
  const i18n = useBcspI18n();
  const observedAt = formatTime(status.freshness.observedAt, (value) =>
    i18n.formatDate(value, { dateStyle: 'medium', timeStyle: 'short' }), i18n);
  return (
    <article className="watch-telemetry__section" data-freshness={status.freshness.state}>
      <div className="watch-workspace__identity">
        <strong className="watch-workspace__index">{status.sectionKey.index}</strong>
        <FreshnessBadge state={status.freshness.state} />
        <span className="watch-workspace__badge" data-state={status.state}>
          {i18n.t(openStateMessageKeys[status.state])}
        </span>
      </div>
      <p className="watch-workspace__meta"><samp>{status.sectionKey.term} / {status.sectionKey.campus}</samp></p>
      <p className="watch-workspace__meta">{i18n.t('watch.telemetry.observed', { time: observedAt })}</p>
      <p className="watch-workspace__meta">{i18n.t('watch.telemetry.lag', {
        certainty: status.freshness.uncertainty === null
          ? i18n.t('common.certain')
          : i18n.t(openUncertaintyMessageKeys[status.freshness.uncertainty]),
        lag: i18n.formatNumber(status.schedulerLagMilliseconds),
      })}</p>
    </article>
  );
}

function resourceLabel(resource: WatchTelemetryResourceState, i18n: BcspI18nRuntime): string {
  if (resource.kind === 'SECTION' && resource.sectionKey !== null) {
    return i18n.t('watch.telemetry.resource_section', { index: resource.sectionKey.index });
  }
  const batch = resource.batch;
  return i18n.t('watch.telemetry.resource_batch', {
    campus: batch?.campus ?? i18n.t('common.unknown'),
    term: batch?.term ?? i18n.t('common.unknown'),
  });
}

function resourceTime(resource: WatchTelemetryResourceState, i18n: BcspI18nRuntime): string {
  if (resource.lastSuccessAt === null) return i18n.t('common.not_observed');
  const timestamp = Date.parse(resource.lastSuccessAt);
  return Number.isFinite(timestamp)
    ? i18n.formatDate(timestamp, { hour: '2-digit', minute: '2-digit' })
    : i18n.t('common.invalid_timestamp');
}

function TelemetryResourceState({ resource }: { readonly resource: WatchTelemetryResourceState }) {
  const i18n = useBcspI18n();
  const watch = useLiveWatch();
  const lastSuccess = resourceTime(resource, i18n);
  // Tone is a fact about the evidence, not about how loudly we can say it: a read
  // still in flight is BUSY, held-over data is WARN, and only a request that
  // actually failed with nothing behind it earns the danger surface.
  const tone = resource.loading
    ? 'busy'
    : resource.availability === 'CURRENT'
      ? 'ok'
      : resource.availability === 'LKG' || resource.error === null
        ? 'warn'
        : 'danger';
  // A refusal the server will repeat is not an outage, and "temporarily
  // unavailable" would promise a recovery that no amount of waiting brings.
  const contractError = resource.error !== null && !resource.error.retryable;
  const message = resource.loading
    ? i18n.t('watch.telemetry.resource_loading')
    : contractError
      ? i18n.t('watch.telemetry.resource_contract_error', {
        status: resource.error.httpStatus === null
          ? i18n.t('common.not_exposed')
          : i18n.formatNumber(resource.error.httpStatus),
        code: resource.error.apiCode ?? i18n.t('common.not_exposed'),
      })
      : resource.error !== null && resource.availability === 'LKG'
        ? i18n.t('watch.telemetry.resource_lkg_error', { time: lastSuccess })
        : resource.error !== null
          ? i18n.t('watch.telemetry.resource_error_no_data')
          : resource.availability === 'LKG'
            ? i18n.t('watch.telemetry.resource_lkg', { time: lastSuccess })
            : resource.availability === 'ERROR_NO_DATA'
              ? i18n.t('watch.telemetry.resource_no_data')
              : i18n.t('watch.telemetry.resource_current', { time: lastSuccess });
  return (
    <article
      className="watch-telemetry__resource"
      data-availability={resource.availability}
      data-loading={resource.loading || undefined}
      data-tone={tone}
    >
      <div>
        <h4>{resourceLabel(resource, i18n)}</h4>
        <p aria-live="polite" className="watch-workspace__meta" role={resource.error === null ? 'status' : 'alert'}>
          {message}
        </p>
      </div>
      {resource.error === null ? null : (
        <div className="watch-telemetry__resource-actions">
          {contractError ? null : (
            <ActionButton
              busy={resource.loading}
              busyLabel={i18n.t('watch.telemetry.resource_loading')}
              onClick={() => void watch.retryTelemetryResource(resource.key)}
            >
              {i18n.t('watch.telemetry.retry')}
            </ActionButton>
          )}
          <details className="watch-workspace__diagnostics">
            <summary>{i18n.t('watch.diagnostics.summary')}</summary>
            <dl className="watch-workspace__diagnostic-facts">
              <Fact label={i18n.t('watch.telemetry.http_status')} value={resource.error.httpStatus === null
                ? i18n.t('common.not_exposed')
                : i18n.formatNumber(resource.error.httpStatus)} />
              <Fact label={i18n.t('watch.telemetry.api_code')} value={resource.error.apiCode === null ? i18n.t('common.not_exposed') : <samp>{resource.error.apiCode}</samp>} />
              <Fact label={i18n.t('watch.telemetry.trace_id')} value={resource.error.traceId === null ? i18n.t('common.not_exposed') : <samp>{resource.error.traceId}</samp>} />
            </dl>
          </details>
        </div>
      )}
    </article>
  );
}

function OpenTelemetryPanel() {
  const i18n = useBcspI18n();
  const watch = useLiveWatch();
  const hasTelemetryTargets = watch.selected.length > 0 || watch.active.length > 0;
  return (
    <section className="watch-telemetry" aria-labelledby="watch-telemetry-title">
      <details className="watch-workspace__diagnostics">
        <summary>
          <h3 className="watch-workspace__section-title" id="watch-telemetry-title">{i18n.t('watch.telemetry.title')}</h3>
        </summary>
        <div className="watch-telemetry__body">
          <div className="watch-workspace__section-head">
            <dl className="watch-workspace__diagnostic-facts">
              <Fact label={i18n.t('watch.diagnostics.transport')} value={`WebSocket / ${watch.connection}`} />
            </dl>
            <ActionButton busy={watch.telemetryLoading} onClick={() => void watch.refreshTelemetry()}>
              {i18n.t('watch.telemetry.read')}
            </ActionButton>
          </div>
          {watch.telemetryResources.length === 0 ? null : (
            <div className="watch-telemetry__resources">
              {watch.telemetryResources.map((resource) => (
                <TelemetryResourceState key={resource.key} resource={resource} />
              ))}
            </div>
          )}
          {watch.batchStatuses.length === 0 && !hasTelemetryTargets ? (
            <p className="watch-workspace__empty">{i18n.t('watch.telemetry.empty')}</p>
          ) : watch.batchStatuses.length > 0 ? (
            <div className="watch-telemetry__grid">
              {watch.batchStatuses.map((status) => (
                <BatchTelemetry key={`${status.batch.term}-${status.batch.campus}`} status={status} />
              ))}
            </div>
          ) : null}
          {watch.sectionStatuses.length === 0 ? null : (
            <div className="watch-telemetry__sections" role="group" aria-label={i18n.t('watch.telemetry.sections_label')}>
              {watch.sectionStatuses.map((status) => (
                <SectionTelemetry key={sectionLabel(status.sectionKey)} status={status} />
              ))}
            </div>
          )}
        </div>
      </details>
    </section>
  );
}

function ActiveActions({ watchItem }: { readonly watchItem: ActiveWatchView }) {
  const i18n = useBcspI18n();
  const watch = useLiveWatch();
  return (
    <div className="watch-workspace__actions">
      <ActionButton onClick={() => watch.resetAudibleCount(watchItem)}>{i18n.t('watch.clear_audible_count')}</ActionButton>
      <ActionButton onClick={() => watch.stop(watchItem)} tone="danger-outline">{i18n.t('watch.stop_short')}</ActionButton>
    </div>
  );
}

function SelectedSectionManager({
  policy,
  policyReady,
}: {
  readonly policy: WatchPolicyV1;
  readonly policyReady: boolean;
}) {
  const i18n = useBcspI18n();
  const watch = useLiveWatch();
  const connectionSignal = watch.connection === 'OPEN'
    ? 'ready'
    : watch.connection === 'CONNECTING'
      ? 'refreshing'
      : watch.connection === 'ERROR'
        ? 'offline'
      : 'unknown';
  // With durable intent, "not started yet" is a fact about the SERVER's
  // stored rows, not about this page's connection. A section already wanted
  // is not offered again; a section whose intent could not be read is not
  // offered either, because offering it would mean guessing.
  const intentText = watch.intentText ?? (() => i18n.t('common.unknown'));
  const intentEnabled = watch.intentStatus !== 'DISABLED';
  const intentReady = watch.intentStatus === 'READY' && watch.intent !== null;
  const intentUnavailable = watch.intentStatus === 'FAILED';
  // Every section the user can act on, which is NOT the same as the sections
  // they have selected. Standing intent outlives a selection -- a Full Reset
  // of the browsing state, an older build, a row edited from another tab --
  // and a watch that exists but appears in no list is a watch that keeps
  // ringing with nothing to press. So the desk shows the union.
  const managed = useMemo(() => {
    const rows = watch.selected.map((sectionKey) => ({ sectionKey, saved: false }));
    const known = new Set(watch.selected.map(sectionLabel));
    const add = (sectionKey: SectionKey) => {
      if (known.has(sectionLabel(sectionKey))) return;
      known.add(sectionLabel(sectionKey));
      rows.push({ sectionKey, saved: true });
    };
    if (intentReady) {
      for (const entry of watch.intent?.entries ?? []) {
        const live = entry.policy !== null || entry.stopping || entry.running !== null;
        if (live) add(entry.section);
      }
    }
    // The identities the provider says must keep a control, added whether or
    // not the read landed. Dropping them is not caution: for a Section the
    // user never selected, this row is the only STOP control in the product,
    // and the watch behind it may still be running and still ringing. That is
    // true of a read that failed, and just as true of a START whose answer
    // was lost -- the server may already have armed a watch the snapshot on
    // screen says nothing at all about.
    for (const sectionKey of watch.intentSaved) add(sectionKey);
    return rows;
  }, [intentReady, watch.intent, watch.intentSaved, watch.selected]);
  const wantedCount = intentEnabled
    ? managed.filter((row) => findIntentEntry(watch.intent, row.sectionKey)?.policy != null).length
    : 0;
  const inactiveCount = watch.selected.filter((sectionKey) =>
    watch.isWatchable(sectionKey) && (intentEnabled
      ? intentReady && canStartIntent(findIntentEntry(watch.intent, sectionKey))
      : !watch.isActive(sectionKey))).length;
  return (
    <section className="watch-workspace__panel" aria-labelledby="watch-selected-title">
      <header className="watch-workspace__section-head">
        <h3 className="watch-workspace__section-title" id="watch-selected-title">{i18n.t('watch.selected_title')}</h3>
        <span className="watch-workspace__count" role="group" aria-label={i18n.t('watch.selected_count', {
          count: i18n.formatNumber(watch.selected.length),
          max: i18n.formatNumber(watch.maximumSelectedSections),
        })}>
          {i18n.formatNumber(watch.selected.length)}/{i18n.formatNumber(watch.maximumSelectedSections)}
        </span>
        <div className="watch-workspace__status-strip" role="group" aria-label={i18n.t('watch.session_status')}>
          <StatusSignal
            label={connectionLabel(watch.connection, watch.active.length, watch.muted, i18n)}
            state={connectionSignal}
          />
          <Metric label={i18n.t('watch.metric.active')} value={i18n.formatNumber(watch.active.length)} />
          <Metric label={i18n.t('watch.metric.open_episodes')} value={i18n.formatNumber(
            watch.episodes.filter((episode) => episode.state === 'UNACKNOWLEDGED').length,
          )} />
        </div>
      </header>
      {intentUnavailable ? (
        <p className="watch-workspace__empty" data-state="ATTENTION" role="alert">
          {intentText('unavailable_detail')}
        </p>
      ) : null}
      {managed.length === 0 ? (
        <p className="watch-workspace__empty">{i18n.t('watch.selected_empty')}</p>
      ) : (
        <ul className="watch-workspace__list">
          {managed.map(({ sectionKey, saved }) => {
            const active = watch.active.find((value) => sectionLabel(value.sectionKey) === sectionLabel(sectionKey));
            const pending = watch.pending.some((value) => sectionLabel(value) === sectionLabel(sectionKey));
            const observation = watch.observations.find((value) => sectionLabel(value.sectionKey) === sectionLabel(sectionKey));
            const watchable = watch.isWatchable(sectionKey);
            const entry = findIntentEntry(watch.intent, sectionKey);
            // Green comes from ONE place. With durable intent it is the
            // server's stamp matching what the user asked for, and if that
            // could not be read there is no green at all -- the previous
            // read's answer would look identical and mean nothing.
            const reportedIntent = intentEnabled ? watch.intentStateFor(sectionKey) : null;
            const intentState = !watchable && reportedIntent === 'NOT_WATCHING' ? null : reportedIntent;
            const badgeState = intentState === null
              ? (active === undefined ? (watchable ? 'SELECTED' : 'OUT_OF_RANGE') : 'READY')
              : intentState === 'WATCHING'
                ? 'READY'
                : intentState;
            const badgeLabel = watch.intentStatus === 'FAILED'
              ? intentText('unavailable')
              : watch.intentStatus === 'LOADING'
                ? intentText('loading')
                : intentState !== null
                  ? intentText(intentStateMessageKeys[intentState])
                  : pending
                    ? i18n.t('watch.state.starting')
                    : active === undefined
                      ? i18n.t(watchable ? 'watch.state.selected' : 'watch.term_out_of_range')
                      : i18n.t('watch.state.watching');
            const wanted = entry?.policy != null;
            const shownPolicy = entry?.policy ?? active?.policy;
            // Fail closed. Removing a row while the server still wants the
            // section -- or while we could not read whether it does -- takes
            // the only STOP control the user has off the screen and leaves the
            // watch running behind it.
            const removable = watch.isRemovable(sectionKey);
            return (
              <li className="watch-workspace__item" key={sectionLabel(sectionKey)}>
                <div>
                  <div className="watch-workspace__identity">
                    <RouterLink className="watch-workspace__index" to={sectionHref(sectionKey)}>{sectionKey.index}</RouterLink>
                    <span
                      className="watch-workspace__badge"
                      data-state={watch.intentStatus === 'FAILED' ? 'ATTENTION' : badgeState}
                    >
                      {badgeLabel}
                    </span>
                    {saved ? (
                      <span className="watch-workspace__badge" data-state="SAVED">
                        {intentText('unmanaged')}
                      </span>
                    ) : null}
                    {observation === undefined ? null : (
                      <span className="watch-workspace__badge" data-state={observation.state}>
                        {i18n.t(openStateMessageKeys[observation.state])}
                      </span>
                    )}
                  </div>
                  <p className="watch-workspace__meta">{deterministicTermLabel(sectionKey.term, i18n)} · <samp>{sectionKey.campus}</samp></p>
                  {saved ? (
                    <p className="watch-workspace__meta">{intentText('unmanaged_detail')}</p>
                  ) : null}
                  {active === undefined && intentState === null && !watchable ? (
                    <p className="watch-workspace__meta">{i18n.t('watch.term_out_of_range_detail')}</p>
                  ) : null}
                  {entry?.problem == null ? null : (
                    <p className="watch-workspace__meta" data-state="ATTENTION">
                      {intentText(entry.problem.permanent ? 'problem_permanent' : 'problem_transient', {
                        reason: watchReasonText(i18n, startReasons, entry.problem.reason),
                      })}
                    </p>
                  )}
                  {intentEnabled && !removable && !wanted ? (
                    <p className="watch-workspace__meta" data-state="ATTENTION">
                      {intentText('remove_blocked')}
                    </p>
                  ) : null}
                  {shownPolicy === undefined ? null : (
                    <p className="watch-workspace__meta">
                      {i18n.t('watch.policy_summary', {
                        duration: shownPolicy.continuousDuration.kind === 'UNLIMITED'
                          ? i18n.t('watch.unlimited')
                          : `${shownPolicy.continuousDuration.seconds}s`,
                        max: i18n.formatNumber(shownPolicy.maxAudible),
                        mode: i18n.t(watchNotificationMessageKeys[shownPolicy.notificationMode]),
                      })}
                    </p>
                  )}
                </div>
                {intentEnabled
                  ? wanted
                    ? (
                      // The episode controls belong to the watch, not to the
                      // frame that started it. A page that joined after the
                      // watch was armed can still see its alerts, so it must
                      // still be able to act on them -- and it can, because
                      // the authority read carries the id they are addressed
                      // by.
                      <div className="watch-workspace__actions">
                        {active === undefined ? null : (
                          <ActionButton onClick={() => watch.resetAudibleCount(active)}>
                            {i18n.t('watch.clear_audible_count')}
                          </ActionButton>
                        )}
                        <ActionButton
                          onClick={() => void watch.setSectionIntent(sectionKey, null)}
                          tone="danger-outline"
                        >
                          {i18n.t('watch.stop_short')}
                        </ActionButton>
                      </div>
                    )
                    : !removable ? (
                      <div className="watch-workspace__actions">
                        {awaitingStop(entry) && intentReady && (
                          <ActionButton tone="danger-outline" onClick={() => void watch.setSectionIntent(sectionKey, null)}>
                            {intentText('retry_stop')}
                          </ActionButton>
                        )}
                        <ActionButton onClick={() => void watch.refreshIntent()}>{intentText('refresh')}</ActionButton>
                        <ActionButton disabled tone="quiet">{i18n.t('watch.remove')}</ActionButton>
                      </div>
                    ) : (
                      <ActionButton
                        disabled={!removable}
                        onClick={() => watch.remove(sectionKey)}
                        tone="quiet"
                      >
                        {i18n.t('watch.remove')}
                      </ActionButton>
                    )
                  : active === undefined
                    ? (
                      <ActionButton disabled={pending} onClick={() => watch.remove(sectionKey)} tone="quiet">
                        {i18n.t('watch.remove')}
                      </ActionButton>
                    )
                    : <ActiveActions watchItem={active} />}
              </li>
            );
          })}
        </ul>
      )}
      {managed.length === 0 ? null : (
        <div className="watch-workspace__actions">
          <ActionButton
            busy={watch.starting}
            busyLabel={i18n.t('watch.starting_selected')}
            disabled={!policyReady || inactiveCount === 0 || watch.pending.length > 0 || watch.starting}
            onClick={() => void watch.startSelected(policy)}
            tone="accent"
          >
            {i18n.t('watch.start_selected', { count: i18n.formatNumber(inactiveCount) })}
          </ActionButton>
          <ActionButton
            disabled={!policyReady || (!intentEnabled
              ? watch.active.length === 0
              : wantedCount === 0)}
            onClick={() => {
              if (!intentEnabled) {
                watch.active.forEach((item) => watch.updatePolicy(item, policy));
                return;
              }
              // One press, one basis. Every Section the batch touches, and the
              // revision each is compared against, come from the snapshot as
              // it was when the button was clicked -- so a row another tab
              // changed in the meantime is refused rather than overwritten,
              // and a rotation the first item triggers stops the rest instead
              // of being rebased onto.
              void watch.setSectionIntentBatch((basis) => basis.entries.flatMap((entry) =>
                entry.policy === null ? [] : [{ sectionKey: entry.section, policy }]));
            }}
          >
            {i18n.t('watch.apply_policy')}
          </ActionButton>
        </div>
      )}
    </section>
  );
}

function AlertCenter() {
  const i18n = useBcspI18n();
  const watch = useLiveWatch();
  const unacknowledged = watch.episodes.filter((episode) =>
    episode.notificationMode === 'CONTINUOUS' && episode.state === 'UNACKNOWLEDGED');
  const visibleEpisodeIds = new Set(watch.alerts.map((alert) => alert.episode.episodeId));
  const hiddenActionableEpisodes = watch.episodes.filter((episode) =>
    episode.notificationMode === 'CONTINUOUS'
    && (episode.state === 'UNACKNOWLEDGED' || episode.state === 'TIMED_OUT')
    && !visibleEpisodeIds.has(episode.episodeId));
  const empty = watch.alerts.length === 0 && hiddenActionableEpisodes.length === 0;
  return (
    <section aria-labelledby="watch-alerts-title" data-empty={empty || undefined}>
      <header className={empty ? 'watch-workspace__section-head bcsp-visually-hidden' : 'watch-workspace__section-head'}>
        <h3 className="watch-workspace__section-title" id="watch-alerts-title">{i18n.t('watch.alert_center')}</h3>
        {unacknowledged.length === 0 ? null : (
          <ActionButton onClick={watch.acknowledgeAll}>
            {i18n.t('action.acknowledge_all')}
          </ActionButton>
        )}
      </header>
      {empty ? (
        <p className="watch-workspace__empty watch-workspace__lede">{i18n.t('watch.no_alerts')}</p>
      ) : (
        <div className="watch-workspace__alerts">
          {watch.alerts.map((alert) => {
            const episode = watch.episodes.find((candidate) =>
              candidate.episodeId === alert.episode.episodeId) ?? alert.episode;
            return (
            <article className="watch-workspace__alert" key={alert.alertId}>
              <div>
                <h4>{i18n.t('watch.alert_heading', {
                  index: episode.sectionKey.index,
                  state: i18n.t(episodeStateMessageKeys[episode.state]),
                })}</h4>
                <p>{i18n.t('watch.alert_counts', {
                  audible: i18n.formatNumber(episode.audibleCount),
                  max: i18n.formatNumber(episode.maxAudible),
                  observations: i18n.formatNumber(episode.observationCount),
                })}</p>
                <p className="watch-workspace__meta">{i18n.t('watch.alert_dismiss_note')}</p>
              </div>
              <div className="watch-workspace__actions">
                {episode.notificationMode === 'CONTINUOUS' && episode.state === 'UNACKNOWLEDGED' ? (
                  <ActionButton onClick={() => watch.acknowledge(episode)}>{i18n.t('action.acknowledge')}</ActionButton>
                ) : null}
                {episode.notificationMode === 'CONTINUOUS' && episode.state === 'TIMED_OUT' ? (
                  <ActionButton onClick={() => watch.resume(episode)}>{i18n.t('watch.resume_alarm')}</ActionButton>
                ) : null}
                <ActionButton onClick={() => watch.dismissAlert(alert)} tone="quiet">{i18n.t('watch.dismiss_alert')}</ActionButton>
              </div>
            </article>
            );
          })}
          {hiddenActionableEpisodes.map((episode) => (
            <article className="watch-workspace__alert" data-alert-visibility="DISMISSED" key={episode.episodeId}>
              <div>
                <h4>{i18n.t('watch.alert_heading', {
                  index: episode.sectionKey.index,
                  state: i18n.t(episodeStateMessageKeys[episode.state]),
                })}</h4>
                <p>{i18n.t('watch.alert_dismissed', {
                  observations: i18n.formatNumber(episode.observationCount),
                })}</p>
                <p className="watch-workspace__meta">{i18n.t('watch.alert_active_note')}</p>
              </div>
              <div className="watch-workspace__actions">
                {episode.state === 'UNACKNOWLEDGED' ? (
                  <ActionButton onClick={() => watch.acknowledge(episode)}>{i18n.t('action.acknowledge')}</ActionButton>
                ) : (
                  <ActionButton onClick={() => watch.resume(episode)}>{i18n.t('watch.resume_alarm')}</ActionButton>
                )}
              </div>
            </article>
          ))}
        </div>
      )}
    </section>
  );
}

export interface WatchWorkspaceProps {
  readonly maximumAudible?: number | undefined;
  readonly initialPolicy?: WatchPolicyV1 | undefined;
  readonly onPolicyChange?: ((policy: WatchPolicyV1) => void) | undefined;
}

export function WatchWorkspace({
  initialPolicy = DEFAULT_WATCH_POLICY,
  maximumAudible = Number.MAX_SAFE_INTEGER,
  onPolicyChange,
}: WatchWorkspaceProps = {}) {
  const i18n = useBcspI18n();
  const watch = useLiveWatch();
  const [draft, setDraft] = useState<WatchPolicyV1 | null>(null);
  const [continuousConfirmed, setContinuousConfirmed] = useState(false);
  const policy = draft ?? initialPolicy;
  const { notificationMode, maxAudible } = policy;
  const durationKind = policy.continuousDuration.kind;
  const validMaximum = Number.isSafeInteger(maxAudible) && maxAudible >= 1 && maxAudible <= maximumAudible;
  const policyReady = validMaximum && (notificationMode === 'ONE_SHOT' || continuousConfirmed);
  useEffect(() => {
    if (draft !== null && samePolicy(draft, initialPolicy)) setDraft(null);
    if (draft === null && initialPolicy.notificationMode === 'ONE_SHOT') setContinuousConfirmed(false);
  }, [draft, initialPolicy]);
  function changePolicy(next: WatchPolicyV1, confirmed = continuousConfirmed) {
    setDraft(next);
    setContinuousConfirmed(confirmed);
    if (Number.isSafeInteger(next.maxAudible) && next.maxAudible >= 1 && next.maxAudible <= maximumAudible
      && (next.notificationMode === 'ONE_SHOT' || confirmed)) onPolicyChange?.(next);
  }
  const watchAudioWarning = watch.active.length > 0
    && (watch.audioState === 'BLOCKED' || watch.audioState === 'FAILED');

  return (
    <div className="watch-workspace" data-watch-connection={watch.connection}>
      <AlertCenter />
      <div className="watch-workspace__command-grid">
        <SelectedSectionManager policy={policy} policyReady={policyReady} />
        <section aria-labelledby="watch-mode-title" className="watch-workspace__panel">
          <div className="watch-workspace__form">
            <fieldset className="watch-workspace__mode">
              <legend className="watch-workspace__title" id="watch-mode-title">{i18n.t('watch.notification_mode')}</legend>
              <label>
                <input checked={notificationMode === 'ONE_SHOT'} name="watch-mode" onChange={() => changePolicy({ ...policy, notificationMode: 'ONE_SHOT' }, false)} type="radio" />
                {i18n.t('watch.one_shot_detail')}
              </label>
              <label>
                <input checked={notificationMode === 'CONTINUOUS'} name="watch-mode" onChange={() => changePolicy({ ...policy, notificationMode: 'CONTINUOUS' }, false)} type="radio" />
                {i18n.t('watch.continuous_detail')}
              </label>
            </fieldset>
            <div className="watch-workspace__field">
              <label htmlFor="watch-max-audible">{i18n.t('watch.max_audible')}</label>
              <input
                aria-invalid={!validMaximum || undefined}
                aria-describedby={validMaximum ? undefined : "watch-max-error"}
                className="watch-workspace__input"
                id="watch-max-audible"
                max={maximumAudible}
                min="1"
                onChange={(event) => changePolicy({ ...policy, maxAudible: Number(event.currentTarget.value) })}
                step="1"
                type="number"
                value={maxAudible}
              />
              {validMaximum ? null : <span className="watch-workspace__inline-status" id="watch-max-error" role="alert">{maximumAudible === Number.MAX_SAFE_INTEGER ? i18n.t('watch.invalid_max') : i18n.t('watch.invalid_max_range', { max: maximumAudible })}</span>}
            </div>
            {notificationMode === 'CONTINUOUS' ? (
              <>
                <div className="watch-workspace__field">
                  <label htmlFor="watch-duration">{i18n.t('watch.continuous_duration')}</label>
                  <span className="watch-workspace__select-control">
                    <select className="watch-workspace__select" id="watch-duration" onChange={(event) => changePolicy({ ...policy, continuousDuration: event.currentTarget.value === 'FINITE' ? { kind: 'FINITE', seconds: 600 } : { kind: 'UNLIMITED' } })} value={durationKind}>
                      <option value="FINITE">{i18n.t('watch.ten_minutes')}</option>
                      <option value="UNLIMITED">{i18n.t('watch.unlimited_ack')}</option>
                    </select>
                  </span>
                </div>
                <label className="watch-workspace__confirm watch-workspace__confirm--warn">
                  <input checked={continuousConfirmed} onChange={(event) => changePolicy(policy, event.currentTarget.checked)} type="checkbox" />
                  {i18n.t('watch.continuous_confirm')}
                </label>
              </>
            ) : null}
            <div className="watch-workspace__field">
              <label htmlFor="watch-volume">{i18n.t('watch.sound_volume', {
                volume: i18n.formatNumber(watch.volume),
              })}</label>
              <input id="watch-volume" max="100" min="0" onChange={(event) => watch.setVolume(Number(event.currentTarget.value))} type="range" value={watch.volume} />
            </div>
            <div className="watch-workspace__actions">
              <ActionButton
                busy={watch.audioState === 'UNLOCKING'}
                busyLabel={i18n.t('audio.state.unlocking')}
                onClick={() => void watch.testSound()}
              >
                {i18n.t('watch.enable_test_sound')}
              </ActionButton>
              <ActionButton disabled={watch.audioState !== 'READY'} onClick={() => watch.setMuted(!watch.muted)}>
                {i18n.t(watch.muted ? 'watch.unmute' : 'watch.mute')}
              </ActionButton>
              {/*
                Reachable for as long as anything is trying to connect. A page
                waiting out a thirty-second backoff is CLOSED and still on its
                way back, so disabling it there would take the only control
                that stops recovery away at the one moment the user wants it.
              */}
              <ActionButton
                disabled={watch.connection !== 'OPEN'
                  && watch.connection !== 'CONNECTING'
                  && watch.recovery.phase === 'IDLE'}
                onClick={watch.disconnect}
                tone="quiet"
              >{i18n.t('watch.disconnect')}</ActionButton>
            </div>
            <label className="watch-workspace__confirm watch-workspace__confirm--switch">
              <input
                checked={watch.notificationsEnabled}
                onChange={(event) => {
                  const enabled = event.currentTarget.checked;
                  watch.setNotificationsEnabled(enabled);
                  // The ask has to ride THIS click: an await before it, even
                  // on a resolved promise, ends the user activation and the
                  // browser refuses. Same boundary as the readiness region's
                  // ALLOW_NOTIFICATIONS action; a browser that has already
                  // answered is never re-prompted.
                  if (enabled) watch.requestNotificationPermission();
                }}
                type="checkbox"
              />
              {i18n.t('watch.notification.setting')}
            </label>
            <p className="watch-workspace__inline-status">{i18n.t('watch.notification.setting_hint')}</p>
            <p className="watch-workspace__inline-status" role="status">{i18n.t(watch.audioState === 'MUTED' ? 'watch.audio_summary_muted' : 'watch.audio_summary', {
              audio: audioLabel(watch.audioState, i18n),
              audibility: i18n.t(watch.muted ? 'watch.audibility.muted' : 'watch.audibility.audible'),
              mixer: watch.continuousEpisodeIds.length === 0
                ? i18n.t('watch.mixer_idle')
                : i18n.t('watch.mixer_episodes', {
                  count: i18n.formatNumber(watch.continuousEpisodeIds.length),
                }),
            })}</p>
            {watchAudioWarning ? (
              <p className="watch-workspace__notice" role="alert">
                {i18n.t(watch.audioState === 'BLOCKED'
                  ? 'watch.audio_watch_warning.blocked'
                  : 'watch.audio_watch_warning.failed')}
              </p>
            ) : null}
            {notificationMode === 'CONTINUOUS' && !continuousConfirmed ? (
              <p className="watch-workspace__notice" role="alert">{i18n.t('watch.continuous_required')}</p>
            ) : null}
          </div>
        </section>
      </div>
      <OpenTelemetryPanel />
    </div>
  );
}
