import { randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';

export function fixtureTermWindow({ automatic, historical = [], published }) {
  const [currentTerm, nextTerm] = automatic;
  const visibleTerms = [...historical, ...automatic].map((term, index) => {
    const relativeOffset = index - historical.length;
    const autoManaged = relativeOffset >= 0;
    return {
      term, relativeOffset, autoManaged, manualPullAllowed: !autoManaged, watchable: autoManaged,
      publication: published.includes(term) ? 'PUBLISHED' : 'UNPUBLISHED',
    };
  });
  return { currentTerm, nextTerm, visibleTerms };
}

export function fixtureTermSummaries(termWindow, targets) {
  return termWindow.visibleTerms.filter(({ autoManaged }) => autoManaged).map(({ term }) => {
    const rows = targets.filter(({ target }) => target.term === term);
    return { term, readyTargetCount: rows.filter(({ usable }) => usable).length, totalTargetCount: rows.length };
  });
}

export function fixtureTargetVersions({ term, campuses }, point) {
  return campuses.map((campus) => ({ target: { term, campus }, contentVersion: point.contentVersion }));
}

export function fixtureReadyTargets(termWindow, campuses, point) {
  return termWindow.visibleTerms.flatMap(({ term, relativeOffset, autoManaged }) =>
    campuses.map((campus, index) => ({
      target: { campus, term },
      primary: relativeOffset === 0 && index === 0,
      snapshotAvailability: autoManaged ? 'READY' : 'UNREQUESTED',
      workState: 'IDLE',
      stage: null,
      usable: autoManaged,
      catalogContentVersion: autoManaged ? point.contentVersion : null,
      lastCompleteAt: autoManaged ? point.observedAt : null,
      nextRetryAt: null,
      error: null,
    })));
}

export function browserLaunchOptions(env = process.env) {
  return { headless: true, ...(env.BCSP_BROWSER_EXECUTABLE ? { executablePath: env.BCSP_BROWSER_EXECUTABLE } : { channel: 'msedge' }) };
}

export function useOfflineFixture(target, env = process.env) {
  const external = target === 'local' ? env.BCSP_LOCAL_BASE_URL : env.BCSP_PUBLIC_BASE_URL;
  return env.BCSP_VISUAL_OFFLINE_FIXTURE === '1' || !(external || env.BCSP_VISUAL_BASE_URL);
}

export function touchOptions(width) {
  return { hasTouch: width <= 390, isMobile: width <= 390 };
}

export async function assertPointer(page) {
  if (page.viewportSize().width <= 390 && !await page.evaluate(() => matchMedia('(pointer: coarse)').matches)) {
    throw new Error('Expected a coarse pointer in the narrow capture context');
  }
}

export async function captureLivePage(page, baseUrl, path, file) {
  await page.goto(new URL(path, baseUrl).href, { waitUntil: 'domcontentloaded' });
  await page.locator('.bcsp-shell[data-bcsp-product-state="READY"]').waitFor();
  await page.locator(path === '/watch' ? '.watch-workspace:visible' : '.bcsp-workspace__heading').waitFor();
  await page.evaluate(async () => { await document.fonts.ready; });
  await page.screenshot({ animations: 'disabled', path: file });
}

export async function assertTwoSelectedStart(page) {
  await page.locator('.watch-workspace:visible .watch-workspace__list > li').nth(1).waitFor();
  await page.evaluate(() => scrollTo(0, 0));
  await page.waitForFunction(() => scrollY === 0);
  const geometry = await page.locator('.watch-workspace:visible').evaluate((desk) => {
    const button = desk.querySelector('.watch-workspace__actions .bcsp-action--accent');
    const box = button?.getBoundingClientRect();
    return { count: desk.querySelectorAll('.watch-workspace__list > li').length, selected: desk.querySelector('.watch-workspace__count')?.textContent,
      y: scrollY, width: innerWidth, height: innerHeight, top: box?.top, bottom: box?.bottom,
      obstruction: Math.max(0, ...['.bcsp-navigation', '.watch-readiness'].map((selector) =>
        document.querySelector(selector)?.getBoundingClientRect().bottom ?? 0)) };
  });
  if (geometry.count !== 2 || !geometry.selected?.startsWith('2/') || geometry.y !== 0
    || geometry.width !== 1280 || geometry.height !== 720 || geometry.top === undefined || geometry.bottom === undefined
    || geometry.top < geometry.obstruction || geometry.bottom > geometry.height || geometry.bottom <= geometry.top) {
    throw new Error('Two selected Sections at 1280x720: ' + JSON.stringify(geometry));
  }
}

// Serve the built entry and its assets through Playwright's route handler. All API
// traffic is handled by the individual scenario, without a running product host.
export async function installCaptureBuild(page, target, baseUrl, env = process.env) {
  if (!useOfflineFixture(target, env)) return;
  const origin = new URL(baseUrl).origin;
  const root = new URL('../dist/' + target + '/', import.meta.url);
  await page.route(origin + '/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path.startsWith('/api/')) return route.fulfill({ status: 501, body: 'No capture fixture for ' + path });
    if (route.request().resourceType() === 'document') {
      let html = await readFile(new URL(target + '.html', root), 'utf8');
      if (target === 'public') {
        const envelope = { protocolVersion: 1, data: { sessionNonce: randomUUID() } };
        html = html.replace('</head>', '<script id="bcsp-bootstrap" type="application/json">' + JSON.stringify(envelope) + '</script></head>');
      }
      return route.fulfill({ contentType: 'text/html', body: html });
    }
    if (/^\/assets\/[\w.-]+\.js$/u.test(path)) {
      return route.fulfill({ contentType: 'application/javascript', body: await readFile(new URL(path.slice(1), root)) });
    }
    return route.fulfill({ status: 404, body: '' });
  });
  if (target === 'local') {
    await page.routeWebSocket('**/api/v1/local/presence*', () => {});
    await page.route('**/api/v1/local/desired-watch', (route) => route.fulfill({
      json: { protocolVersion: 1, data: { contractVersion: 1, authorityGeneration: 1, entries: [] } },
    }));
  }
}
