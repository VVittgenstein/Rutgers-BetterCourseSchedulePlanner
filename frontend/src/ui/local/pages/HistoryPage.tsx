import { useEffect } from 'react';

import { useBcspI18n } from '../../shared/i18n/runtime';
import {
  deterministicTermLabel,
  episodeStateMessageKeys,
  watchNotificationMessageKeys,
} from '../../shared/i18n/presenter';
import { RouterLink, sectionHref } from '../../shared/routing';
import type { LocalMessageKey } from '../i18n/catalog';
import { useLocalI18n } from '../i18n/runtime';
import type {
  EpisodeDisposition,
  EpisodeHistorySummary,
  HistoryPage as HistoryPageData,
} from '../personal/contracts';
import { LocalPageFrame, type LocalPageAsyncState } from './PageFrame';

const HISTORY_LIMIT = 50;

export interface HistoryPageProps extends LocalPageAsyncState {
  readonly history: HistoryPageData<EpisodeHistorySummary>;
}

function safeDate(
  value: number,
  formatDate: (value: Date | number, options?: Intl.DateTimeFormatOptions) => string,
): string {
  try {
    return formatDate(value, { dateStyle: 'medium', timeStyle: 'medium' });
  } catch {
    return String(value);
  }
}

function dispositionLabel(
  disposition: EpisodeDisposition | null,
  shared: ReturnType<typeof useBcspI18n>,
  local: ReturnType<typeof useLocalI18n>,
): string {
  if (disposition === null) return local.t('local.history.active');
  switch (disposition.kind) {
    case 'SECTION_CLOSED':
      return shared.t(episodeStateMessageKeys.CLOSED);
    case 'ACKNOWLEDGED':
      return shared.t(episodeStateMessageKeys.ACKNOWLEDGED);
    case 'TIMED_OUT':
      return shared.t(episodeStateMessageKeys.TIMED_OUT);
    case 'WATCH_STOPPED':
      return local.t(({
        USER_REQUESTED: 'local.history.stop.user_requested',
        CONNECTION_CLOSED: 'local.history.stop.connection_closed',
        HEARTBEAT_TIMEOUT: 'local.history.stop.heartbeat_timeout',
        SERVICE_STOPPING: 'local.history.stop.service_stopping',
        UNSUPPORTED_TARGET: 'local.history.stop.unsupported_target',
        TERM_OUT_OF_RANGE: 'local.history.stop.term_out_of_range',
      } as const satisfies Record<typeof disposition.reason, LocalMessageKey>)[disposition.reason]);
  }
}

function stateTone(state: EpisodeHistorySummary['state']): string {
  switch (state) {
    case 'UNACKNOWLEDGED':
    case 'TIMED_OUT':
      return 'DANGER';
    case 'ACKNOWLEDGED':
      return 'READY';
    case 'CLOSED':
      return 'CLOSED';
  }
}

export function HistoryPage({
  error,
  history,
  notice,
  onClearError,
  onReload,
  pending = false,
}: HistoryPageProps) {
  const local = useLocalI18n();
  const shared = useBcspI18n();
  const recent = [...history.items]
    .sort((left, right) => right.lastObservedAt - left.lastObservedAt)
    .slice(0, HISTORY_LIMIT);

  useEffect(() => {
    if (onReload === undefined) return;
    void Promise.resolve().then(() => onReload()).catch(() => undefined);
  }, [onReload]);

  return (
    <LocalPageFrame
      {...(error === undefined ? {} : { error })}
      intro={local.t('local.history.intro')}
      {...(notice === undefined ? {} : { notice })}
      {...(onClearError === undefined ? {} : { onClearError })}
      {...(onReload === undefined ? {} : { onReload })}
      pending={pending}
      title={local.t('local.history.title')}
    >
      <section className="local-personal__section">
        <header className="local-personal__section-head">
          <span className="local-personal__meta">
            {local.t('local.history.recent', {
              count: local.formatNumber(recent.length),
              total: local.formatNumber(history.total),
            })}
          </span>
        </header>
        {recent.length === 0 ? (
          <p className="local-personal__notice">{local.t('local.history.empty')}</p>
        ) : (
          <ol className="local-personal__history local-personal__list">
            {recent.map((episode) => {
              const { sectionKey } = episode.identity;
              return (
                <li className="local-personal__card" key={episode.identity.episodeId}>
                  <div className="local-personal__identity">
                    <div>
                      <p className="local-personal__meta">
                        {local.t('local.history.section')} <RouterLink to={sectionHref(sectionKey)}><samp>{sectionKey.index}</samp></RouterLink>
                      </p>
                      <h3 className="local-personal__section-title">{deterministicTermLabel(sectionKey.term, shared)} · <samp>{sectionKey.campus}</samp></h3>
                    </div>
                    <span className="local-personal__badge" data-state={stateTone(episode.state)}>
                      {shared.t(episodeStateMessageKeys[episode.state])}
                    </span>
                  </div>
                  <div className="local-page__history-state">
                    <span className="local-personal__badge" data-state="MODE">
                      {shared.t(watchNotificationMessageKeys[episode.mode])}
                    </span>
                    <span className="local-personal__meta">
                      {local.t('local.history.observations', {
                        count: local.formatNumber(episode.observationCount),
                      })}
                    </span>
                  </div>
                  <dl className="local-personal__facts">
                    <div>
                      <dt>{local.t('local.history.first_seen')}</dt>
                      <dd>{safeDate(episode.firstObservedAt, local.formatDate)}</dd>
                    </div>
                    <div>
                      <dt>{local.t('local.history.last_seen')}</dt>
                      <dd>{safeDate(episode.lastObservedAt, local.formatDate)}</dd>
                    </div>
                    <div>
                      <dt>{local.t('local.history.disposition')}</dt>
                      <dd>{dispositionLabel(
                        episode.disposition,
                        shared,
                        local,
                      )}</dd>
                    </div>
                    <div>
                      <dt>{local.t('local.history.activity_counts')}</dt>
                      <dd>
                        {local.t('local.history.actions', {
                          count: local.formatNumber(episode.actionCount),
                        })}
                        {' / '}
                        {local.t('local.history.audible', {
                          count: episode.audibleCount,
                          number: local.formatNumber(episode.audibleCount),
                        })}
                      </dd>
                    </div>
                  </dl>
                </li>
              );
            })}
          </ol>
        )}
      </section>
    </LocalPageFrame>
  );
}
