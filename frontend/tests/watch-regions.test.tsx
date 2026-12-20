// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { BcspI18nProvider } from '../src/ui/shared/i18n/runtime';
import { AppRouterProvider } from '../src/ui/shared/routing';
import { WatchReadinessRegion } from '../src/ui/shared/watch/WatchReadinessRegion';
import { WatchToastRegion } from '../src/ui/shared/watch/WatchToastRegion';
import type { WatchNotice, WatchNoticeCode } from '../src/ui/shared/watch/LiveWatchProvider';
import type { WatchReadinessAction } from '../src/ui/shared/watch/readiness';

const fixture = vi.hoisted(() => ({
  action: 'NONE' as WatchReadinessAction, stopped: false, notices: [] as WatchNotice[],
  reconnect: vi.fn(), enableSound: vi.fn(), setNotificationsEnabled: vi.fn(), requestNotificationPermission: vi.fn(),
  setMuted: vi.fn(), dismissNotice: vi.fn(),
}));
vi.mock('../src/ui/shared/watch/LiveWatchProvider', () => ({
  useLiveWatch: () => ({ ...fixture, readiness: { level: fixture.stopped ? 'STOPPED' : 'DEGRADED',
    fallbackInUse: false, brokenRing: 'CONNECTION', reason: 'DISCONNECTED', action: fixture.action } }),
}));
afterEach(() => { cleanup(); vi.clearAllMocks(); vi.restoreAllMocks(); fixture.stopped = false; fixture.notices = []; });

describe('readiness repair controls', () => {
  const tree = () => <BcspI18nProvider initialLocale="en-US"><WatchReadinessRegion /></BcspI18nProvider>;
  it.each([
    ['RECONNECT', 'reconnect'], ['ENABLE_SOUND', 'enableSound'], ['ALLOW_NOTIFICATIONS', 'requestNotificationPermission'], ['UNMUTE', 'setMuted'],
  ] as const)('activates %s from the resident status region', (action, method) => {
    fixture.action = action;
    render(tree());
    fireEvent.click(within(screen.getByRole('status')).getByRole('button'));
    expect(fixture[method]).toHaveBeenCalledTimes(1);
    if (method === 'setMuted') expect(fixture.setMuted).toHaveBeenCalledWith(false);
    if (method === 'requestNotificationPermission') {
      expect(fixture.setNotificationsEnabled).toHaveBeenCalledWith(true);
      expect(fixture.setNotificationsEnabled.mock.invocationCallOrder[0]!).toBeLessThan(fixture[method].mock.invocationCallOrder[0]!);
    }
  });
  it('removes the measured sticky offset on STOPPED and unmount', () => {
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 200, 36));
    const view = render(tree());
    const height = () => document.documentElement.style.getPropertyValue('--bcsp-readiness-height');
    expect(height()).toBe('36px');
    fixture.stopped = true; view.rerender(tree());
    expect(height()).toBe(''); expect(screen.queryByRole('status')).toBeNull();
    fixture.stopped = false; view.rerender(tree());
    expect(height()).toBe('36px'); view.unmount(); expect(height()).toBe('');
  });
});

describe('notification events and reasons', () => {
  const codes: WatchNoticeCode[] = ['SELECTION_LIMIT', 'SELECTION_SAVE_FAILED', 'SELECTION_BLOCKED', 'TERM_OUT_OF_RANGE',
    'START_REJECTED', 'COMMAND_FAILED', 'CONNECTION_LOST', 'WATCH_STOPPED', 'AUDIO_BLOCKED', 'AUDIO_FAILED',
    'AUDIO_CAP_REACHED', 'AUDIO_CUE_QUEUED', 'WATCH_ALERT_OPEN'];
  const rejected = ['MAX_ACTIVE_WATCHES', 'ALREADY_ACTIVE', 'SECTION_NOT_FOUND', 'TARGET_UNAVAILABLE', 'UNSUPPORTED_TARGET', 'TERM_OUT_OF_RANGE', 'CONNECTION_CLOSING'];
  const stopped = ['USER_REQUESTED', 'CONNECTION_CLOSED', 'HEARTBEAT_TIMEOUT', 'SERVICE_STOPPING', 'UNSUPPORTED_TARGET', 'TERM_OUT_OF_RANGE'];
  const translations: Record<string, readonly [string, string]> = {
    MAX_ACTIVE_WATCHES: ['The active watch limit has been reached.', '正在监看的课节数已达上限。'],
    ALREADY_ACTIVE: ['This Section is already being watched.', '此课节已在监看中。'],
    SECTION_NOT_FOUND: ['This Section could not be found.', '找不到此课节。'],
    TARGET_UNAVAILABLE: ['Data for this term and campus is unavailable.', '此学期与校区的数据暂不可用。'],
    UNSUPPORTED_TARGET: ['This campus is no longer supported for watching.', '此校区已不支持监看。'],
    TERM_OUT_OF_RANGE: ['This term is no longer in the three-term watch range (the current term and the next two terms). The selection is retained so you can remove it.', '该学期已不在“当前学期及后续两个学期”的可监看范围内；选择会保留，供你识别并删除。'],
    CONNECTION_CLOSING: ['The watch connection is closing.', '监看连接正在关闭。'],
    USER_REQUESTED: ['Stopped by user.', '已按用户要求停止。'],
    CONNECTION_CLOSED: ['The watch connection closed.', '监看连接已关闭。'],
    HEARTBEAT_TIMEOUT: ['The connection heartbeat timed out.', '连接心跳已超时。'],
    SERVICE_STOPPING: ['The service is stopping.', '服务正在停止。'],
    NEW_REASON: ['The service did not provide a recognized reason.', '服务未提供可识别的原因。'],
  };
  it.each(['en-US', 'zh-CN'] as const)('renders every event and reason in %s, with native links to the alert and Section', (locale) => {
    const key = { term: '92026', campus: 'NB', index: '12345' };
    fixture.notices = codes.flatMap((code) =>
      (code === 'START_REJECTED' ? [...rejected, 'NEW_REASON'] : code === 'WATCH_STOPPED' ? [...stopped, 'NEW_REASON'] : ['OPEN_ALERT'])
        .map((detail) => ({ code, detail, sectionKey: key, tone: 'ALERT' as const })))
      .map((notice, id) => ({ ...notice, id, ...(notice.code === 'SELECTION_LIMIT' && { maximum: 255 }), ...(notice.code === 'AUDIO_CAP_REACHED' && { audible: { count: 3, limit: 5 } }) }));
    render(<AppRouterProvider initialPath="/"><BcspI18nProvider initialLocale={locale}><WatchToastRegion /></BcspI18nProvider></AppRouterProvider>);
    const alerts = screen.getAllByRole('alert').map((region) => region.closest('article')!);
    expect(new Set(alerts.map((el) => el.dataset.code))).toEqual(new Set(codes));
    const sectionText = locale === 'en-US' ? 'Fall 2026 · NB · 12345' : '2026年秋季 · NB · 12345';
    for (const [index, el] of alerts.entries()) {
      expect(el.textContent).toContain(sectionText);
      expect(el.textContent).not.toMatch(/OPEN_ALERT|[A-Z]+_[A-Z_]+/u);
      if (el.dataset.code === 'START_REJECTED' || el.dataset.code === 'WATCH_STOPPED') {
        const reason = fixture.notices[index]!.detail!;
        expect(el.querySelector('.watch-toast__detail')?.textContent).toBe(sectionText + ' · ' + translations[reason]![locale === 'en-US' ? 0 : 1]);
      } else if (el.dataset.code === 'SELECTION_LIMIT') {
        expect(el.textContent).toContain(locale === 'en-US' ? 'The service limit is 255 Sections.' : '服务上限为 255 个课节。');
      } else if (el.dataset.code === 'AUDIO_CAP_REACHED') {
        expect(el.textContent).toContain(locale === 'en-US' ? '3 of 5 audible cues played.' : '已播放 3 次提示音，上限 5 次。');
      }
    }
    const unknown = alerts.filter((_, index) => fixture.notices[index]?.detail === 'NEW_REASON');
    expect(unknown).toHaveLength(2);
    const opened = alerts.find((el) => el.dataset.code === 'WATCH_ALERT_OPEN')!;
    expect(within(opened).getAllByRole('link').map((el) => el.getAttribute('href'))).toEqual(['/watch', '/sections/92026/NB/12345']);
  });
});
