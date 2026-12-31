// Playwright display evidence for the local Superset 6.1.0 BI test.
//
// Credentials arrive only through child environment variables.  All network
// requests outside localhost are aborted before leaving the browser; Chrome
// telemetry/background networking flags are disabled and DNS for other hosts
// is mapped to NOTFOUND.  The script records only sanitized page text, request
// origins that were blocked, and a screenshot.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const baseUrl = process.env.LH_BI_BASE_URL;
const user = process.env.LH_BI_USER;
const password = process.env.LH_BI_PASSWORD;
const chartId = process.env.LH_BI_CHART_ID;
const phase = process.env.LH_BI_PHASE || 'evidence';
const evidenceDir = process.env.LH_BI_EVIDENCE_DIR;
const expected = JSON.parse(process.env.LH_BI_EXPECT || '[]');

if (!baseUrl || !user || !password || !chartId || !evidenceDir) {
  console.error('missing required LH_BI_* environment variables');
  process.exit(2);
}

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '../../..');
const playwrightCandidates = [
  path.join(repoRoot, 'node_modules', 'playwright', 'index.mjs'),
  path.join(repoRoot, 'node_modules', '.pnpm', 'node_modules', 'playwright', 'index.mjs'),
  path.join(repoRoot, 'node_modules', '.pnpm', 'playwright@1.66.0', 'node_modules', 'playwright', 'index.mjs'),
];
let playwrightPath = null;
for (const candidate of playwrightCandidates) {
  if (fs.existsSync(candidate)) {
    playwrightPath = candidate;
    break;
  }
}
if (!playwrightPath) {
  console.error('Playwright package was not found in local node_modules (no download attempted)');
  process.exit(3);
}
const { chromium } = await import(pathToFileURL(playwrightPath).href);

const chromeCandidates = [
  process.env.LH_BI_CHROME,
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  '/Applications/Chromium.app/Contents/MacOS/Chromium',
].filter(Boolean);
const executablePath = chromeCandidates.find((candidate) => fs.existsSync(candidate));
if (!executablePath) {
  console.error('local Chrome executable was not found');
  process.exit(4);
}

const externalAttempts = new Set();
const browser = await chromium.launch({
  executablePath,
  headless: true,
  args: [
    '--disable-background-networking',
    '--disable-component-update',
    '--disable-default-apps',
    '--disable-sync',
    '--disable-domain-reliability',
    '--disable-client-side-phishing-detection',
    '--disable-breakpad',
    '--disable-crash-reporter',
    '--disable-field-trial-config',
    '--disable-features=Translate,BackForwardCache,AcceptCHFrame,MediaRouter,OptimizationHints,NetworkTimeServiceQuerying,SignInProfileCreation',
    '--metrics-recording-only',
    '--no-first-run',
    '--no-default-browser-check',
    '--safebrowsing-disable-auto-update',
    '--disable-quic',
    '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost',
  ],
});
const context = await browser.newContext({
  viewport: { width: 1440, height: 1000 },
  serviceWorkers: 'block',
  locale: 'en-US',
});
await context.route('**/*', async (route) => {
  const requestUrl = new URL(route.request().url());
  const isLocal = requestUrl.hostname === '127.0.0.1' || requestUrl.hostname === 'localhost';
  if (isLocal || requestUrl.protocol === 'data:' || requestUrl.protocol === 'blob:') {
    await route.continue();
  } else {
    externalAttempts.add(requestUrl.origin + requestUrl.pathname);
    await route.abort('blockedbyclient');
  }
});

const result = {
  phase,
  url: null,
  title: null,
  screenshot: null,
  page_text: '',
  external_blocked: [],
  chart_text_found: false,
  errors: [],
};
try {
  const page = await context.newPage();
  page.on('pageerror', (err) => result.errors.push(String(err.message || err).slice(0, 300)));
  await page.goto(baseUrl + '/login/', { waitUntil: 'domcontentloaded', timeout: 60000 });
  await page.locator('#username').waitFor({ state: 'visible', timeout: 30000 });
  await page.locator('#username').fill(user);
  await page.locator('#password').fill(password);
  await page.locator('button[type="submit"]').first().click();
  await page.waitForURL((url) => !url.pathname.startsWith('/login'), { timeout: 30000 });
  const dashboard = process.env.LH_BI_DASHBOARD_ID;
  // Match a label and its metrics together despite table tabs and D3 minus signs.
  const normalize = (value) => dashboard ? value.replaceAll('−', '-').replace(/\s+/g, ' ') : value;
  const route = dashboard
    ? '/superset/dashboard/' + encodeURIComponent(dashboard) + '/?force=true'
    : '/explore/?slice_id=' + encodeURIComponent(chartId);
  const start = performance.now();
  await page.goto(baseUrl + route, {
    waitUntil: 'domcontentloaded',
    timeout: 60000,
  });
  // Give the page's data request time to settle; wait for expected
  // aggregate labels/values to be visible when provided.
  const rows = JSON.parse(process.env.LH_BI_DASHBOARD_ROWS || '[]');
  const deadline = Date.now() + 45000;
  let text = '';
  while (Date.now() < deadline) {
    text = await page.locator('body').innerText().catch(() => '');
    text = normalize(text);
    const foundAll = expected.every((needle) => text.includes(needle));
    let tablesReady = true;
    if (foundAll && rows.length) {
      const tables = await page.locator('table').allInnerTexts().catch(() => []);
      tablesReady = tables.filter(table => rows.every(row => normalize(table).includes(row))).length >= 2;
    }
    if (foundAll && tablesReady && text.length > 0) {
      result.display_ms = Math.round(performance.now() - start);
      result.chart_text_found = true;
      break;
    }
    await page.waitForTimeout(dashboard ? 100 : 500);
  }
  if (!result.chart_text_found && expected.length === 0) {
    result.chart_text_found = text.length > 0;
  }
  await page.waitForTimeout(1500);
  result.url = page.url();
  result.title = await page.title();
  result.page_text = (await page.locator('body').innerText().catch(() => '')).slice(0, 4000);
  result.page_text = normalize(result.page_text);
  fs.mkdirSync(evidenceDir, { recursive: true });
  const screenshotPath = path.join(evidenceDir, `${phase}.png`);
  await page.screenshot({ path: screenshotPath, fullPage: true });
  result.screenshot = screenshotPath;
  result.screenshot_bytes = fs.statSync(screenshotPath).size;
} catch (err) {
  result.errors.push(String(err && err.stack ? err.stack : err).slice(0, 1000));
  process.exitCode = 1;
} finally {
  result.external_blocked = Array.from(externalAttempts).sort();
  await browser.close();
}
console.log(JSON.stringify(result));
