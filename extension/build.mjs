// Builds the extension for both browser families:
//   dist/chrome   — Chrome, Brave, Arc, Edge (load unpacked; plus dist/boris-browser-extension-chrome.zip)
//   dist/firefox  — Firefox, LibreWolf (plus dist/boris-browser-extension-firefox.xpi)
import { build } from 'esbuild'
import { cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { execFileSync } from 'node:child_process'

const base = JSON.parse(readFileSync('manifest.base.json', 'utf8'))
const targets = {
  chrome: {
    ...base,
    background: { service_worker: 'background.js' },
    options_page: 'options.html',
  },
  firefox: {
    ...base,
    // Firefox runs MV3 background code as an event page, not a service worker.
    background: { scripts: ['background.js'] },
    options_ui: { page: 'options.html', open_in_tab: true },
    browser_specific_settings: {
      gecko: {
        id: 'boris-save@withboris.com',
        strict_min_version: '140.0', // data_collection_permissions needs 140+ (LibreWolf/Firefox)
        // The URL, title and description of pages you choose to save are
        // published to Nostr relays.
        data_collection_permissions: { required: ['browsingActivity', 'websiteContent'] },
      },
      gecko_android: { strict_min_version: '142.0' },
    },
  },
}

rmSync('dist', { recursive: true, force: true })
for (const [name, manifest] of Object.entries(targets)) {
  const out = `dist/${name}`
  mkdirSync(out, { recursive: true })
  await build({
    entryPoints: { background: 'src/background.js', popup: 'src/popup.js', options: 'src/options.js' },
    outdir: out,
    bundle: true,
    format: 'iife',
    target: name === 'chrome' ? 'chrome120' : 'firefox121',
    logLevel: 'warning',
  })
  cpSync('static', out, { recursive: true })
  writeFileSync(`${out}/manifest.json`, JSON.stringify(manifest, null, 2))
  console.log(`built ${out}`)
}
// A .xpi is a zip of the extension's files (manifest at the root).
execFileSync('zip', ['-qr', '../boris-browser-extension-firefox.xpi', '.'], { cwd: 'dist/firefox' })
console.log('built dist/boris-browser-extension-firefox.xpi')
// Chrome/Brave/Edge/Arc: unzip, then "Load unpacked" (off-store .crx files
// are blocked on macOS and Windows).
execFileSync('zip', ['-qr', '../boris-browser-extension-chrome.zip', '.'], { cwd: 'dist/chrome' })
console.log('built dist/boris-browser-extension-chrome.zip')
