import type { WatchIntentState } from './intent';

export type IntentLabel = Lowercase<WatchIntentState>
  | 'read_failed' | 'loading' | 'unavailable' | 'unavailable_detail' | 'unmanaged' | 'unmanaged_detail'
  | 'remove_blocked' | 'problem_permanent' | 'problem_transient' | 'retry_stop' | 'refresh' | 'selection_failed';

export type IntentText = (label: IntentLabel, values?: Readonly<Record<string, string | number>>) => string;

export const intentStateMessageKeys = {
  NOT_WATCHING: 'not_watching', PREPARING: 'preparing', WATCHING: 'watching',
  STOPPING: 'stopping', ATTENTION: 'attention',
} as const satisfies Record<WatchIntentState, IntentLabel>;
