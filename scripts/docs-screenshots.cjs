// Screenshots for docs/screenshots (README and the guides): signs in to a
// development server filled by scripts/demo-data.py and takes each page at
// 1440 x 900 (2x). Needs Playwright.
//   node scripts/docs-screenshots.cjs [names...]
// Server and account: ONDURA_URL (default http://127.0.0.1:8080),
// ONDURA_USER (anna.berger@example.com), ONDURA_PASSWORD (Demo-Passw0rd!).
const { chromium } = require('playwright');
const path = require('path');
const URL = (process.env.ONDURA_URL || 'http://127.0.0.1:8080').replace(/\/$/, '');
const USER = process.env.ONDURA_USER || 'anna.berger@example.com';
const PW = process.env.ONDURA_PASSWORD || 'Demo-Passw0rd!';
const OUT = path.resolve(__dirname, '../docs/screenshots');
const only = process.argv.slice(2);
const wait = (p, ms = 1500) => p.waitForTimeout(ms);
const text = async (p, t) => { await p.getByText(t, { exact: true }).first().click(); await wait(p, 2500); };
const openFile = (name) => async (p) => { await p.getByText(name, { exact: true }).first().dblclick(); await wait(p, 6000); };
// name, path, steps
const SHOTS = [
  ['home', '/', null],
  ['webmail', '/mail', async (p) => { await text(p, 'Termin nächste Woche'); }],
  ['calendar', '/mail/calendar', async (p) => { await p.getByRole('button', { name: 'Week', exact: true }).first().click(); await wait(p, 2000); }],
  ['tasks', '/tasks', null],
  ['cloud', '/files', null],
  ['word', '/files', openFile('Angebot Messestand 2027.docx')],
  ['excel', '/files', openFile('Budget 2027.xlsx')],
  ['powerpoint', '/files', openFile('Quartalsbericht Q4.pptx')],
  ['pdf', '/files', openFile('Angebot Messestand (unterschrieben).pdf')],
  ['sites', '/sites', async (p) => { await text(p, 'Marketing'); }],
  ['meet', '/meet', async (p) => { await text(p, 'Projekt Atlas'); }],
  ['admin-center', '/admin', async (p) => {
    const pw = p.locator('input[type=password]:visible');
    if (await pw.count()) { await p.locator('input:visible').first().fill(USER); await pw.first().fill(PW); await p.keyboard.press('Enter'); await wait(p, 3000); }
    await text(p, 'Accounts');
  }],
];
(async () => {
  const b = await chromium.launch();
  const ctx = await b.newContext({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 2, locale: 'en-US', timezoneId: 'Europe/Berlin' });
  const p = await ctx.newPage();
  await p.goto(URL + '/auth');
  await p.fill('#le', USER);
  await p.fill('#lp', PW);
  await p.keyboard.press('Enter');
  await wait(p, 3000);
  for (const [name, route, steps] of SHOTS) {
    if (only.length && !only.includes(name)) continue;
    await p.goto(URL + route);
    await wait(p, 3000);
    try { if (steps) await steps(p); } catch (e) { console.log(name, 'STEP FAIL', e.message.split('\n')[0]); }
    await p.mouse.move(1439, 899);
    await wait(p, 500);
    await p.screenshot({ path: path.join(OUT, name + '.png') });
    console.log(name, p.url());
  }
  await b.close();
})();
