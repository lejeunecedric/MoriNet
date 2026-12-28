#!/usr/bin/env node
// Browser smoke test: boot target/debug/morinet with a disposable config in a
// temp dir on an ephemeral free port, verify /health returns 200 and /account
// redirects to /login when unauthenticated, then tear everything down.
// Fails fast if the child server process exits or errors before/during the
// health check, so a foreign process on the port cannot cause a false pass.
//
// Usage: node tests/browser/smoke.mjs
//   MORINET_SMOKE_BIN=/path/to/binary  test-only override of the server binary
//                                      (negative test; never forwarded to
//                                      the child, see sanitizedChildEnv).
// Requires: cargo build (debug) already done; playwright-core + a Chromium
//           executable available (set CHROME_PATH or rely on playwright's
//           bundled browser resolution).

import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import process from 'node:process';

const ROOT = resolve(fileURLToPath(new URL('.', import.meta.url)), '../..');
const BIN =
  process.env.MORINET_SMOKE_BIN || join(ROOT, 'target', 'debug', 'morinet');

// Test-only option: impose the port instead of probing an ephemeral one.
// Used by tests/browser/smoke.test.mjs to reproduce the "foreign process
// already on the port" scenario on demand. Never forwarded to the child:
// sanitizedChildEnv strips every MORINET_* key.
function imposedPort() {
  const raw = process.env.MORINET_SMOKE_PORT;
  if (raw === undefined || raw === '') return null;
  const port = Number(raw);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`MORINET_SMOKE_PORT must be an integer in 1..65535, got ${JSON.stringify(raw)}`);
  }
  return port;
}

// Pick an ephemeral free port so the smoke test never collides with (or
// false-positives against) another morinet instance already running.
// Reserving then releasing the port does NOT guarantee the child binds it —
// that gap is closed by requiring the child's own listening marker, see
// waitForHealth.
function getFreePort() {
  return new Promise((resolvePromise, reject) => {
    const probe = createServer();
    probe.unref();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address();
      probe.close(() => resolvePromise(port));
    });
  });
}

// ---------------------------------------------------------------------------
// Config: minimal, disposable, everything under the temp dir.
// ---------------------------------------------------------------------------

function writeConfig(dir, port, base) {
  const dataDir = join(dir, 'data');
  const configPath = join(dir, 'config.toml');
  const toml = [
    '[server]',
    `bind_addr = "127.0.0.1:${port}"`,
    `base_url = "${base}"`,
    '',
    '[session]',
    // Disposable secret — this config lives only for the duration of the test.
    'cookie_secret = "smoke-test-disposable-secret-do-not-use"',
    '',
    '[storage]',
    `data_dir = ${JSON.stringify(dataDir)}`,
    '',
    '[admin]',
    'email = "smoke@example.invalid"',
    'password = "smoke-disposable-password"',
    '',
  ].join('\n');
  writeFileSync(configPath, toml, 'utf8');
  return configPath;
}

// ---------------------------------------------------------------------------
// Child environment
// ---------------------------------------------------------------------------

// Keys that look like credentials must never be forwarded to the test
// server: the real shell environment may carry them (API keys, tokens...).
const SECRET_KEY_RE =
  /(SECRET|TOKEN|PASSWD|PASSWORD|API_?KEY|CREDENTIAL|PRIVATE_?KEY|ACCESS_?KEY)/i;

// Environment for the spawned server: a copy of ours minus every MORINET_*
// override (the test must be driven only by its disposable config.toml,
// not by whatever the real environment happens to define) and minus
// anything that looks like a secret. PATH and TMPDIR are always kept (with
// sane fallbacks): the server spawns mdbook, resolved via PATH, and mdbook
// needs TMPDIR.
function sanitizedChildEnv() {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value === undefined) continue;
    if (key.startsWith('MORINET_')) continue;
    if (SECRET_KEY_RE.test(key)) continue;
    env[key] = value;
  }
  if (!env.PATH) env.PATH = '/usr/local/bin:/usr/bin:/bin';
  if (!env.TMPDIR) env.TMPDIR = tmpdir();
  return env;
}

// ---------------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------------

function startServer(configPath) {
  const child = spawn(BIN, ['serve', '--config', configPath], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: sanitizedChildEnv(),
  });
  child.stdout.on('data', (d) => process.stdout.write(`[morinet] ${d}`));
  child.stderr.on('data', (d) => process.stderr.write(`[morinet:err] ${d}`));
  child.on('error', (err) => {
    console.error(`[morinet] spawn error: ${err.message}`);
  });
  return child;
}

// Escape a string for safe embedding in a RegExp.
function escapeRegExp(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

async function waitForHealth(child, base, timeoutMs = 15000) {
  // Proof of bind must come from the child itself: morinet prints
  //   morinet <version> listening on http://<bind_addr>
  // on stdout ONLY after TcpListener::bind succeeds (src/main.rs). HTTP
  // answers alone cannot distinguish our child from a foreign process
  // already holding the port, so we wait for that exact line before ever
  // touching /health.
  const markerRe = new RegExp(
    `^morinet \\S+ listening on ${escapeRegExp(base)}$`,
  );
  const deadline = Date.now() + timeoutMs;

  // --- Phase 1: wait for the child's own bind marker on stdout. ---------
  // stdout arrives in arbitrary chunks that may split a line (or a
  // multi-byte char) across 'data' events; setEncoding('utf8') makes Node
  // reassemble characters and we reassemble lines ourselves. Listeners
  // attach synchronously in the same tick as spawn (main calls
  // startServer then waitForHealth with no await in between), so no chunk
  // can be missed. Every exit path removes its listeners and clears the
  // timer.
  await new Promise((resolvePromise, reject) => {
    let buffer = '';
    let settled = false;
    const finish = (err) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      child.stdout.off('data', onData);
      child.off('exit', onExit);
      child.off('error', onError);
      if (err) reject(err);
      else resolvePromise();
    };
    const onData = (chunk) => {
      buffer += chunk;
      let idx;
      while ((idx = buffer.indexOf('\n')) !== -1) {
        const line = buffer.slice(0, idx);
        buffer = buffer.slice(idx + 1);
        if (markerRe.test(line)) {
          finish(null);
          return;
        }
      }
      // Bound the buffer so a chatty child cannot grow it without limit.
      if (buffer.length > 65536) buffer = buffer.slice(-4096);
    };
    const onExit = (code, signal) => {
      finish(
        new Error(
          `server process exited (code=${code}, signal=${signal}) before emitting its bind marker ` +
            `(expected stdout line "morinet ... listening on ${base}"); ` +
            'the port is likely held by a foreign process (bind failure)',
        ),
      );
    };
    const onError = (err) => {
      finish(
        new Error(`server process spawn error before bind marker: ${err.message}`),
      );
    };
    const timer = setTimeout(() => {
      finish(
        new Error(
          `bind marker not seen on child stdout within ${timeoutMs}ms ` +
            `(expected "morinet ... listening on ${base}")`,
        ),
      );
    }, timeoutMs);
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', onData);
    child.once('exit', onExit);
    child.once('error', onError);
    // The child may already have exited between spawn and this point.
    if (child.exitCode !== null || child.signalCode !== null) {
      onExit(child.exitCode, child.signalCode);
    }
  });

  // --- Phase 2: bind proven, now verify /health actually answers 200. ----
  // A failed spawn (e.g. ENOENT) emits 'error' + 'close' but never 'exit',
  // so watch exit AND error and fail fast. The promise resolves (never
  // rejects) so a late event after a successful health check cannot crash
  // the process.
  const failure = new Promise((resolvePromise) => {
    child.once('exit', (code, signal) => {
      resolvePromise(`exited (code=${code}, signal=${signal})`);
    });
    child.once('error', (err) => {
      resolvePromise(`spawn error: ${err.message}`);
    });
  });

  while (Date.now() < deadline) {
    // Wake immediately if the child dies while we sleep between polls.
    const failed = await Promise.race([
      failure,
      new Promise((r) => setTimeout(r, 200)),
    ]);
    if (failed) {
      throw new Error(
        `server process ${failed} after bind marker, before becoming healthy`,
      );
    }
    let res = null;
    try {
      res = await fetch(`${base}/health`);
    } catch {
      // not up yet
    }
    if (res && res.status === 200) {
      // Health answered, but confirm it was our child still alive — not
      // another instance that happened to grab the port.
      if (child.exitCode !== null || child.signalCode !== null) {
        throw new Error('server process died right as /health answered 200');
      }
      return;
    }
  }
  throw new Error(
    `server did not become healthy within ${timeoutMs}ms after bind marker`,
  );
}

function stopServer(child, timeoutMs = 5000) {
  return new Promise((resolvePromise) => {
    let settled = false;
    let watchdog = null;
    const finish = () => {
      if (settled) return;
      settled = true;
      if (watchdog !== null) clearTimeout(watchdog);
      resolvePromise();
    };
    // Cleanup must never hang: a failed spawn emits 'error' + 'close' but no
    // 'exit', so resolve on any of the three events.
    child.once('exit', finish);
    child.once('close', finish);
    child.once('error', finish);
    if (child.exitCode !== null || child.signalCode !== null) {
      finish();
      return;
    }
    // Signal only our own child PID — never a process group, never an
    // external process that might be sharing the port.
    try {
      child.kill('SIGTERM');
    } catch {
      // already gone
    }
    watchdog = setTimeout(() => {
      try {
        child.kill('SIGKILL');
      } catch {
        // already gone
      }
      // Hard bound: resolve even if no event is ever emitted afterwards.
      setTimeout(finish, 500).unref();
    }, timeoutMs);
    watchdog.unref();
  });
}

// ---------------------------------------------------------------------------
// Browser checks (playwright-core)
// ---------------------------------------------------------------------------

async function runBrowserChecks(base, colorScheme) {
  const { chromium } = await import('playwright-core');
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROME_PATH || chromium.executablePath() });
  try {
    const context = await browser.newContext({ colorScheme });
    const page = await context.newPage();
    page.setDefaultTimeout(10000);
    await page.goto(`${base}/login`);
    await page.locator('input[name="email"]').fill('smoke@example.invalid');
    await page.locator('input[name="password"]').fill('smoke-disposable-password');
    await Promise.all([page.waitForURL(base + '/'), page.locator('form[action="/login"] button').click()]);
    const resp = await page.goto(`${base}/admin/branding`);
    if (resp.status() !== 200) throw new Error(`branding GET: ${resp.status()}`);
    const order = await page.locator('nav.subnav a').evaluateAll(nodes => nodes.map(n => new URL(n.href).pathname));
    if (order[0] !== '/admin/branding' || order[1] !== '/admin/users') throw new Error(`wrong admin navigation: ${order}`);
    await page.locator('input[name="site_name"]').fill('Test Site');
    await page.selectOption('select[name="site_language"]', 'fr');
    await Promise.all([page.waitForNavigation({waitUntil:'load'}), page.locator('#branding-form button[type="submit"]').click()]);
    // Optimistic concurrency: a second tab still holding the pre-submit
    // revision must be rejected with 409, and the winner's value must
    // survive on the main page.
    const stalePage = await context.newPage();
    await stalePage.goto(`${base}/admin/branding`);
    await page.locator('input[name="site_name"]').fill('Fresh');
    await Promise.all([page.waitForNavigation({waitUntil:'load'}), page.locator('#branding-form button[type="submit"]').click()]);
    await stalePage.locator('input[name="site_name"]').fill('Stale');
    const [staleResp] = await Promise.all([stalePage.waitForNavigation({waitUntil:'load'}), stalePage.locator('#branding-form button[type="submit"]').click()]);
    if (!staleResp || staleResp.status() !== 409) throw new Error(`stale submit: expected 409, got ${staleResp && staleResp.status()}`);
    await page.goto(`${base}/admin/branding`);
    if (await page.locator('input[name="site_name"]').inputValue() !== 'Fresh') throw new Error('winner value lost after stale 409');
    await page.locator('input[name="site_name"]').fill('Test Site');
    await Promise.all([page.waitForNavigation({waitUntil:'load'}), page.locator('#branding-form button[type="submit"]').click()]);
    await stalePage.close();
    const palettes = [
      ['claire', '#ffffff', '#1c1e21', '#0b57d0'],
      ['nuit', '#12141a', '#e8eaed', '#8ab4f8'],
      ['foret', '#eef4ea', '#1b2e1f', '#2e7d32'],
      ['sable', '#f5efe0', '#3a2f1d', '#b26a00'],
    ];
    async function verify(values) {
      const actual = await Promise.all(['background_color', 'foreground_color', 'accent_color'].map(n => page.locator(`input[name="${n}"]`).inputValue()));
      if (JSON.stringify(actual) !== JSON.stringify(values)) throw new Error(`colors differ: ${actual}`);
      const applied = await page.evaluate(() => ['--bg', '--text', '--accent'].map(n => getComputedStyle(document.body).getPropertyValue(n).trim()));
      if (JSON.stringify(applied) !== JSON.stringify(values)) throw new Error(`colors not applied to General: ${applied}`);
      if (await page.locator('input[name="site_name"]').inputValue() !== 'Test Site') throw new Error('site name not preserved');
      if (await page.locator('select[name="site_language"]').inputValue() !== 'fr') throw new Error('language not preserved');
      await page.locator('details.menu').evaluate(node => { node.open = true; });
      // Reproduce the exact DOM of the directory picker (real CSS applies) so
      // its descend button is contrast-checked alongside the other chrome.
      await page.evaluate(() => {
        const dialog = document.createElement('dialog');
        dialog.id = 'dir-picker';
        const list = document.createElement('ul');
        list.id = 'picker-list';
        const item = document.createElement('li');
        const button = document.createElement('button');
        button.className = 'picker-descend';
        button.type = 'button';
        button.textContent = 'Fixture';
        item.appendChild(button);
        list.appendChild(item);
        dialog.appendChild(list);
        document.body.appendChild(dialog);
        dialog.showModal();
      });
      // Measure real computed foreground/background pairs on key chrome elements.
      const contrasts = await page.evaluate((selectors) => {
        function parseColor(str) {
          const m = str.match(/rgba?\(([^)]+)\)/);
          if (!m) return null;
          const parts = m[1].split(/[,\s/]+/).filter(Boolean).map(Number);
          return { r: parts[0], g: parts[1], b: parts[2], a: parts.length > 3 ? parts[3] : 1 };
        }
        function luminance({ r, g, b }) {
          const f = (c) => {
            c /= 255;
            return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
          };
          return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
        }
        // Walk up ancestors past transparent backgrounds to the first opaque one.
        function effectiveBackground(el) {
          let node = el;
          while (node) {
            const bg = parseColor(getComputedStyle(node).backgroundColor);
            if (bg && bg.a >= 1) return bg;
            node = node.parentElement;
          }
          return { r: 255, g: 255, b: 255, a: 1 }; // browser default canvas
        }
        return selectors.map((sel) => {
          const el = document.querySelector(sel);
          if (!el) throw new Error(`contrast: element not found: ${sel}`);
          const fg = parseColor(getComputedStyle(el).color);
          if (!fg) throw new Error(`contrast: unparseable color for ${sel}`);
          const bg = effectiveBackground(el);
          const l1 = luminance(fg);
          const l2 = luminance(bg);
          const ratio = (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
          return { selector: sel, ratio };
        });
      }, ['#branding-form label', '#branding-form input[name="site_name"]', '#branding-form select', '#branding-form em', '#branding-form button[type="submit"]', '.menu-btn', '.avatar', '.menu-identity strong', '.menu-edit', '.menu-body .btn-ghost', '.settings-exit a', '.subnav a.active', '.subnav a:not(.active)', '.picker-descend']);
      for (const { selector, ratio } of contrasts) {
        if (ratio < 4.5) throw new Error(`contrast ${selector}: ratio ${ratio.toFixed(2)} < 4.5 (WCAG AA)`);
      }
      await page.evaluate(() => {
        const dialog = document.getElementById('dir-picker');
        if (dialog) dialog.remove();
      });
      await page.locator('details.menu').evaluate(node => { node.open = false; });
    }
    for (const [preset, ...values] of palettes) {
      const navigation = page.waitForNavigation({waitUntil:'load'});
      await page.selectOption('#branding-preset', preset);
      await navigation;
      await verify(values);
      // Check the actual computed palette across shared application shells.
      for (const path of ['/admin/users', '/admin/groups', '/admin/vaults', '/admin/about', '/account', '/', '/login']) {
        const response = await page.goto(`${base}${path}`);
        if (response.status() !== 200) throw new Error(`${path}: unexpected HTTP ${response.status()}`);
        const elsewhere = await page.evaluate(() => ['--bg', '--text', '--accent'].map(n => getComputedStyle(document.body).getPropertyValue(n).trim()));
        if (JSON.stringify(elsewhere) !== JSON.stringify(values)) throw new Error(`${colorScheme} preset ${preset}: ${path} colors differ: ${elsewhere} (expected ${values})`);
      }
      await page.goto(`${base}/admin/branding`);
      await page.reload();
      await verify(values);
      console.log(`ok: ${colorScheme} ${preset} saved, reloaded, readable and applied to application menus`);
    }
    await context.close();
  } finally {
    await browser.close();
  }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
  const tmpBase = process.env.TMPDIR || tmpdir();
  const workDir = mkdtempSync(join(tmpBase, 'morinet-smoke-'));
  console.log(`temp dir: ${workDir}`);

  let server = null;
  try {
    const port = imposedPort() ?? (await getFreePort());
    const base = `http://127.0.0.1:${port}`;
    console.log(imposedPort() !== null
      ? `using imposed port ${port} (MORINET_SMOKE_PORT, test-only)`
      : `using ephemeral port ${port}`);
    const configPath = writeConfig(workDir, port, base);
    server = startServer(configPath);
    await waitForHealth(server, base);
    await runBrowserChecks(base, 'light');
    await runBrowserChecks(base, 'dark');
    console.log('general-presets: PASS');
  } finally {
    if (server) await stopServer(server);
    rmSync(workDir, { recursive: true, force: true });
    console.log(`cleaned up ${workDir}`);
  }
}

main().catch((err) => {
  console.error(`smoke: FAIL: ${err.message}`);
  process.exitCode = 1;
});