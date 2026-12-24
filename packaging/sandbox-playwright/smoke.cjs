// Build-time check for the sandbox template image: the Chromium that
// Playwright installed must start headless and render a page with no
// network. Run by the Dockerfile with `--network=none`; a failure fails the
// image build. It then records what the image holds in SANDBOX_RECORD.
'use strict';

const { execFileSync } = require('child_process');
const fs = require('fs');
const { chromium } = require('playwright');

const PAGE = 'data:text/html,<title>rustgrid-sandbox-ok</title><p id="p">ok</p>';

async function launch(options) {
  const browser = await chromium.launch({ headless: true, ...options });
  try {
    const page = await browser.newPage();
    await page.goto(PAGE);
    const title = await page.title();
    const text = await page.textContent('#p');
    if (title !== 'rustgrid-sandbox-ok' || text !== 'ok') {
      throw new Error(`unexpected page: title=${title} text=${text}`);
    }
    return browser.version();
  } finally {
    await browser.close();
  }
}

(async () => {
  // The default headless launch (the headless shell) and the full browser.
  const headlessShell = await launch({});
  const chromiumBrowser = await launch({ channel: 'chromium' });
  const env = process.env;
  // The platform Node itself runs on, in the builder's words: this is the
  // sandbox guest's platform and has to be the one the image is labelled with.
  const running = `${process.platform}/${{ x64: 'amd64' }[process.arch] || process.arch}`;
  if (running !== env.GUEST_PLATFORM) {
    throw new Error(`built for ${env.GUEST_PLATFORM} but running on ${running}`);
  }
  const record = {
    playwright_version: env.PLAYWRIGHT_VERSION,
    chromium_revision_dir: env.CHROMIUM_REVISION_DIR,
    browsers_path: env.PLAYWRIGHT_BROWSERS_PATH,
    installed: fs.readdirSync(env.PLAYWRIGHT_BROWSERS_PATH).sort(),
    base_template: env.SANDBOX_TEMPLATE,
    base_os: env.BASE_OS,
    platform: env.GUEST_PLATFORM,
    node_version: process.version,
    npm_version: execFileSync('npm', ['--version'], { encoding: 'utf8' }).trim(),
    // What Rust builds link through; the Dockerfile has already proven both run.
    cc_version: execFileSync('cc', ['--version'], { encoding: 'utf8' }).split('\n')[0].trim(),
    pkg_config_version: execFileSync('pkg-config', ['--version'], { encoding: 'utf8' }).trim(),
    started: { headless_shell: headlessShell, chromium: chromiumBrowser },
  };
  for (const [name, value] of Object.entries(record)) {
    if (value === undefined || value === '') throw new Error(`${name} is not set`);
  }
  const text = `${JSON.stringify(record, null, 2)}\n`;
  fs.writeFileSync(env.SANDBOX_RECORD, text);
  process.stdout.write(text);
})().catch((error) => {
  process.stderr.write(`Chromium smoke test failed: ${error && error.stack ? error.stack : error}\n`);
  process.exit(1);
});
