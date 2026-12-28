#!/usr/bin/env node
// Compatibility test: old converted-book chrome plus the new i18n shim.
import { createServer } from 'node:http';
import { readFileSync } from 'node:fs';
import { chromium } from 'playwright-core';

const oldScript = readFileSync(new URL('./fixtures/morinet-legacy.js', import.meta.url), 'utf8');
const shim = readFileSync(new URL('../../assets/legacy-chrome-i18n.js', import.meta.url), 'utf8');
const server = createServer((req, res) => {
  const url = new URL(req.url, 'http://127.0.0.1');
  if (url.pathname === '/old.js') {
    res.writeHead(200, { 'content-type': 'text/javascript' });
    res.end(oldScript);
    return;
  }
  const lang = ['en', 'fr', 'es', 'de'].includes(url.searchParams.get('lang')) ? url.searchParams.get('lang') : 'en';
  res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
  res.end(`<!doctype html><html lang="ja"><head><meta name="morinet-ui-language" content="${lang}"><script src="/old.js" defer></script></head><body><main><p id="book-text">Unchanged book</p></main><ul id="mdbook-theme-list"></ul><script>${shim}</script></body></html>`);
});
let browser;
try {
  await new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
  const base = `http://127.0.0.1:${server.address().port}`;
  browser = await chromium.launch({ headless: true, executablePath: process.env.CHROME_PATH || chromium.executablePath() });
  const page = await browser.newPage();
  page.setDefaultTimeout(10000);
  for (const [lang, close, reset, looks] of [
    ['en', 'Close this vault', 'Reset zoom', 'Looks'],
    ['fr', 'Fermer ce coffre', 'Réinitialiser le zoom', 'Apparence'],
    ['es', 'Cerrar esta bóveda', 'Restablecer zoom', 'Aspecto'],
    ['de', 'Diesen Tresor schließen', 'Zoom zurücksetzen', 'Aussehen'],
  ]) {
    await page.goto(`${base}/?lang=${lang}`);
    await page.waitForFunction(expected => document.querySelector('#morinet-close-vault')?.getAttribute('aria-label') === expected, close);
    const result = await page.evaluate(() => ({
      close: document.querySelector('#morinet-close-vault')?.getAttribute('aria-label'),
      reset: document.querySelector('#km-zoom-reset')?.getAttribute('aria-label'),
      looks: document.querySelector('#morinet-looks-light')?.parentElement?.previousElementSibling?.textContent,
      book: document.querySelector('#book-text')?.textContent,
      bookLang: document.documentElement.lang,
    }));
    if (result.close !== close || result.reset !== reset || result.looks !== looks || result.book !== 'Unchanged book' || result.bookLang !== 'ja') throw new Error(`${lang}: ${JSON.stringify(result)}`);
    console.log(`ok: legacy chrome ${lang}; book content and language unchanged`);
  }
  console.log('legacy-i18n: PASS');
} finally {
  if (browser) await browser.close();
  await new Promise(resolve => server.close(resolve));
}
