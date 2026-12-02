import type { LocalSettings } from './contracts';

/** Carry only edits made against base onto a newer stored or pending value. */
export function mergeSettingsEdits(draft: LocalSettings, base: LocalSettings, incoming: LocalSettings): LocalSettings {
  const pick = <T,>(edited: T, previous: T, next: T) => edited === previous ? next : edited;
  const duration = draft.soundPolicy.continuousDuration;
  const oldDuration = base.soundPolicy.continuousDuration;
  const durationEdited = duration.kind !== oldDuration.kind
    || (duration.kind === 'FINITE' && oldDuration.kind === 'FINITE' && duration.seconds !== oldDuration.seconds);
  return {
    localeOverride: pick(draft.localeOverride, base.localeOverride, incoming.localeOverride),
    catalogRefreshMinutes: pick(draft.catalogRefreshMinutes, base.catalogRefreshMinutes, incoming.catalogRefreshMinutes),
    openRefreshSeconds: pick(draft.openRefreshSeconds, base.openRefreshSeconds, incoming.openRefreshSeconds),
    watchFastLaneSeconds: pick(draft.watchFastLaneSeconds, base.watchFastLaneSeconds, incoming.watchFastLaneSeconds),
    volumePercent: pick(draft.volumePercent, base.volumePercent, incoming.volumePercent),
    soundPolicy: {
      notificationMode: pick(draft.soundPolicy.notificationMode, base.soundPolicy.notificationMode, incoming.soundPolicy.notificationMode),
      maxAudible: pick(draft.soundPolicy.maxAudible, base.soundPolicy.maxAudible, incoming.soundPolicy.maxAudible),
      continuousDuration: durationEdited ? duration : incoming.soundPolicy.continuousDuration,
    },
  };
}
