// The extension's logic, independent of the browser it runs in: everything
// takes the extension API (`browser`) and the relay publisher as inputs, so
// it runs the same in Chrome/Brave, Firefox/LibreWolf, and in tests.
//
// The unlocked key lives only in `storage.session` (memory, cleared when the
// browser quits); `storage.local` holds just the passphrase-encrypted
// ncryptsec, the pubkey and the user's write relays.

import {
  WRITE_RELAYS,
  bytesToHex,
  decryptKey,
  deletionTemplate,
  finalizeEvent,
  hexToBytes,
  webBookmarkTemplate,
} from './nostr.js'

export function createBoris({ browser, publish, fetchWriteRelays = async () => null, now = () => Math.floor(Date.now() / 1000) }) {
  const local = browser.storage.local
  const session = browser.storage.session

  async function config() {
    const { ncryptsec, pubkey, relays } = await local.get(['ncryptsec', 'pubkey', 'relays'])
    return { ncryptsec, pubkey, relays: relays || [] }
  }

  async function unlockedKey() {
    const { sk } = await session.get('sk')
    return sk ? hexToBytes(sk) : null
  }

  async function setBadge(text, color = '#6b46c1') {
    await browser.action.setBadgeText({ text })
    if (text) await browser.action.setBadgeBackgroundColor({ color })
  }

  async function status() {
    const c = await config()
    const { pending } = await session.get('pending')
    return { configured: !!c.ncryptsec, unlocked: !!(await unlockedKey()), pubkey: c.pubkey, pending: pending || null }
  }

  async function unlock(passphrase) {
    const c = await config()
    if (!c.ncryptsec) throw new Error('Set up your key in the extension options first')
    const sk = decryptKey(c.ncryptsec, passphrase)
    await session.set({ sk: bytesToHex(sk) })
    await setBadge('')
    // Follow relay-list changes made in other clients (in the background).
    refreshRelays(c.pubkey).catch(() => {})
  }

  /** Re-reads the user's NIP-65 write relays; keeps the old list on failure. */
  async function refreshRelays(pubkey) {
    if (!pubkey) return
    const found = await fetchWriteRelays(pubkey)
    if (Array.isArray(found) && found.length) await local.set({ relays: found, relaysCheckedAt: now() })
  }

  async function signAndPublish(template) {
    const sk = await unlockedKey()
    if (!sk) throw new Error('locked')
    const event = finalizeEvent(template, sk)
    const c = await config()
    const relays = await publish(event, [...new Set([...c.relays, ...WRITE_RELAYS])])
    return { event, relays: relays.length }
  }

  async function save({ url, title, description, tags }) {
    const result = await signAndPublish(webBookmarkTemplate(url, title, description, tags, now()))
    await session.remove('pending')
    await setBadge('✓', '#2e7d32')
    setTimeout(() => setBadge('').catch(() => {}), 2500)
    return result
  }

  const handlers = {
    status: () => status(),
    unlock: (msg) => unlock(msg.passphrase),
    lock: () => session.remove('sk'),
    save: (msg) => save(msg),
    undo: (msg) => signAndPublish(deletionTemplate(msg.event, now())),
  }

  /** Runtime message → `{ ok, value }` or `{ ok: false, error }`. */
  async function handleMessage(msg) {
    const handler = handlers[msg?.type]
    if (!handler) return { ok: false, error: `unknown message ${msg?.type}` }
    try {
      return { ok: true, value: await handler(msg) }
    } catch (e) {
      return { ok: false, error: e?.message || String(e) }
    }
  }

  /** Right-click "Save link/page to Boris". Locked: remember it, ask to unlock. */
  async function handleMenuClick(info, tab) {
    const isLink = info.menuItemId === 'save-link'
    const url = isLink ? info.linkUrl : tab?.url
    const title = isLink ? info.selectionText : tab?.title
    try {
      await save({ url, title })
      return 'saved'
    } catch (e) {
      if (e.message === 'locked') {
        await session.set({ pending: { url, title } })
        await setBadge('🔒')
        try {
          await browser.action.openPopup?.()
        } catch {
          // Not allowed here: the badge tells the user to open the popup.
        }
        return 'locked'
      }
      await setBadge('!', '#c62828')
      return 'failed'
    }
  }

  function onInstalled({ reason }) {
    browser.contextMenus.create({ id: 'save-link', title: 'Save link to Boris', contexts: ['link'] })
    browser.contextMenus.create({ id: 'save-page', title: 'Save page to Boris', contexts: ['page'] })
    if (reason === 'install') browser.runtime.openOptionsPage()
  }

  return { handleMessage, handleMenuClick, onInstalled }
}
