// The extension's full flow, against an in-memory browser and a fake relay
// publisher — no network, nothing published.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { generateSecretKey, getPublicKey, verifyEvent } from 'nostr-tools/pure'
import { createBoris } from '../src/core.js'
import { WRITE_RELAYS, bytesToHex, encryptKey } from '../src/nostr.js'

function storageArea() {
  const m = new Map()
  return {
    m,
    async get(keys) {
      const out = {}
      for (const k of [].concat(keys)) if (m.has(k)) out[k] = structuredClone(m.get(k))
      return out
    },
    async set(obj) {
      for (const [k, v] of Object.entries(obj)) m.set(k, structuredClone(v))
    },
    async remove(keys) {
      for (const k of [].concat(keys)) m.delete(k)
    },
  }
}

function fakeBrowser() {
  const b = {
    storage: { local: storageArea(), session: storageArea() },
    badges: [],
    menus: [],
    popupsOpened: 0,
    optionsOpened: 0,
  }
  b.action = {
    setBadgeText: async ({ text }) => void b.badges.push(text),
    setBadgeBackgroundColor: async () => {},
    openPopup: async () => void b.popupsOpened++,
  }
  b.contextMenus = { create: (m) => void b.menus.push(m.id) }
  b.runtime = { openOptionsPage: () => void b.optionsOpened++ }
  return b
}

function fakeRelays({ fail = false } = {}) {
  const published = []
  const publish = async (event, relays) => {
    if (fail) throw new Error('No relay accepted the bookmark (timeout)')
    published.push({ event, relays })
    return relays.slice(0, 3) // three relays accepted
  }
  return { published, publish }
}

/** What the options page does: store only the encrypted key. */
async function setUp(browser, sk, passphrase, relays = ['wss://my.relay']) {
  await browser.storage.local.set({ ncryptsec: encryptKey(sk, passphrase), pubkey: getPublicKey(sk), relays })
}

test('full flow: set up, unlock, save, undo', async () => {
  const browser = fakeBrowser()
  const relays = fakeRelays()
  const boris = createBoris({ browser, publish: relays.publish, now: () => 1_800_000_000 })
  const sk = generateSecretKey()

  let st = await boris.handleMessage({ type: 'status' })
  assert.deepEqual(st.value, { configured: false, unlocked: false, pubkey: undefined, pending: null })

  await setUp(browser, sk, 'correct horse battery')
  assert.equal((await boris.handleMessage({ type: 'save', url: 'https://a.com' })).error, 'locked', 'no key unlocked yet')

  const wrong = await boris.handleMessage({ type: 'unlock', passphrase: 'nope' })
  assert.equal(wrong.ok, false)
  assert.equal(wrong.error, 'Wrong passphrase')
  assert.equal((await boris.handleMessage({ type: 'unlock', passphrase: 'correct horse battery' })).ok, true)
  st = await boris.handleMessage({ type: 'status' })
  assert.equal(st.value.unlocked, true)

  const saved = await boris.handleMessage({
    type: 'save',
    url: 'https://blog.example/post?x=1',
    title: ' A Post ',
    description: 'Worth reading',
  })
  assert.equal(saved.ok, true)
  assert.equal(saved.value.relays, 3)
  const { event, relays: sentTo } = relays.published[0]
  assert.ok(verifyEvent(event), 'signed correctly')
  assert.equal(event.pubkey, getPublicKey(sk))
  assert.equal(event.kind, 39701)
  assert.deepEqual(event.tags.slice(0, 3), [['d', 'blog.example/post?x=1'], ['published_at', '1800000000'], ['title', 'A Post']])
  assert.equal(event.content, 'Worth reading')
  assert.ok(sentTo.includes('wss://my.relay'), "the user's own relays")
  assert.ok(WRITE_RELAYS.every((r) => sentTo.includes(r)), 'and the shared write relays the app reads')
  assert.equal(new Set(sentTo).size, sentTo.length, 'no duplicates')
  assert.equal(browser.badges.at(-1), '✓')

  const undone = await boris.handleMessage({ type: 'undo', event })
  assert.equal(undone.ok, true)
  const deletion = relays.published[1].event
  assert.equal(deletion.kind, 5)
  assert.deepEqual(deletion.tags[1], ['a', `39701:${event.pubkey}:blog.example/post?x=1`])
})

test('unlocking refreshes the relay list (other clients may have changed it)', async () => {
  const browser = fakeBrowser()
  const boris = createBoris({ browser, publish: fakeRelays().publish, fetchWriteRelays: async () => ['wss://new.relay'], now: () => 5 })
  await setUp(browser, generateSecretKey(), 'pass phrase 123', ['wss://old.relay'])
  await boris.handleMessage({ type: 'unlock', passphrase: 'pass phrase 123' })
  await new Promise((r) => setTimeout(r, 10)) // background refresh
  const { relays, relaysCheckedAt } = await browser.storage.local.get(['relays', 'relaysCheckedAt'])
  assert.deepEqual(relays, ['wss://new.relay'])
  assert.equal(relaysCheckedAt, 5)

  // A failed lookup keeps the previous list.
  const b2 = fakeBrowser()
  const boris2 = createBoris({ browser: b2, publish: fakeRelays().publish, fetchWriteRelays: async () => { throw new Error('offline') } })
  await setUp(b2, generateSecretKey(), 'pass phrase 123', ['wss://old.relay'])
  await boris2.handleMessage({ type: 'unlock', passphrase: 'pass phrase 123' })
  await new Promise((r) => setTimeout(r, 10))
  assert.deepEqual((await b2.storage.local.get('relays')).relays, ['wss://old.relay'])
})

test('the decrypted key never reaches persistent storage', async () => {
  const browser = fakeBrowser()
  const boris = createBoris({ browser, publish: fakeRelays().publish })
  const sk = generateSecretKey()
  await setUp(browser, sk, 'pass phrase 123')
  await boris.handleMessage({ type: 'unlock', passphrase: 'pass phrase 123' })
  const persisted = JSON.stringify([...browser.storage.local.m.entries()])
  assert.ok(!persisted.includes(bytesToHex(sk)), 'no hex secret key in storage.local')
  assert.ok(browser.storage.session.m.has('sk'), 'unlocked key is session-only')
  await boris.handleMessage({ type: 'lock' })
  assert.ok(!browser.storage.session.m.has('sk'), 'lock forgets it')
})

test('right-click save while locked remembers the link, then saves it after unlock', async () => {
  const browser = fakeBrowser()
  const relays = fakeRelays()
  const boris = createBoris({ browser, publish: relays.publish })
  const sk = generateSecretKey()
  await setUp(browser, sk, 'pass phrase 123')

  const outcome = await boris.handleMenuClick({ menuItemId: 'save-link', linkUrl: 'https://x.com/a', selectionText: 'X' }, { url: 'https://page' })
  assert.equal(outcome, 'locked')
  assert.equal(browser.badges.at(-1), '🔒')
  assert.equal(browser.popupsOpened, 1, 'asks to unlock')
  const { value } = await boris.handleMessage({ type: 'status' })
  assert.deepEqual(value.pending, { url: 'https://x.com/a', title: 'X' })

  // The popup unlocks, then saves the pending link (not the current tab).
  await boris.handleMessage({ type: 'unlock', passphrase: 'pass phrase 123' })
  await boris.handleMessage({ type: 'save', ...value.pending })
  assert.equal(relays.published[0].event.tags[0][1], 'x.com/a')
  assert.equal((await boris.handleMessage({ type: 'status' })).value.pending, null, 'pending cleared')

  // Unlocked: right-click saves straight away; "page" saves the tab.
  assert.equal(await boris.handleMenuClick({ menuItemId: 'save-page' }, { url: 'https://tab.example/', title: 'Tab' }), 'saved')
  assert.equal(relays.published[1].event.tags[0][1], 'tab.example/')
})

test('relay failures are reported, not swallowed', async () => {
  const browser = fakeBrowser()
  const boris = createBoris({ browser, publish: fakeRelays({ fail: true }).publish })
  const sk = generateSecretKey()
  await setUp(browser, sk, 'pass phrase 123')
  await boris.handleMessage({ type: 'unlock', passphrase: 'pass phrase 123' })
  const r = await boris.handleMessage({ type: 'save', url: 'https://a.com' })
  assert.equal(r.ok, false)
  assert.match(r.error, /No relay accepted/)
  assert.equal(await boris.handleMenuClick({ menuItemId: 'save-page' }, { url: 'https://a.com' }), 'failed')
  assert.equal(browser.badges.at(-1), '!')
})

test('install adds the menus and opens setup', async () => {
  const browser = fakeBrowser()
  const boris = createBoris({ browser, publish: fakeRelays().publish })
  boris.onInstalled({ reason: 'install' })
  assert.deepEqual(browser.menus, ['save-link', 'save-page'])
  assert.equal(browser.optionsOpened, 1)
  boris.onInstalled({ reason: 'update' })
  assert.equal(browser.optionsOpened, 1, 'updates do not reopen setup')
})

test('unknown or invalid input is handled', async () => {
  const browser = fakeBrowser()
  const boris = createBoris({ browser, publish: fakeRelays().publish })
  assert.equal((await boris.handleMessage({ type: 'bogus' })).ok, false)
  const sk = generateSecretKey()
  await setUp(browser, sk, 'pass phrase 123')
  await boris.handleMessage({ type: 'unlock', passphrase: 'pass phrase 123' })
  const r = await boris.handleMessage({ type: 'save', url: 'about:blank' })
  assert.equal(r.ok, false)
  assert.match(r.error, /web pages/)
})
