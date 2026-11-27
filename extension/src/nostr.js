// Nostr helpers for the Boris extension. Event shapes match web Boris and the
// native app (crates/boris-core/src/events.rs) exactly.

import { finalizeEvent, getPublicKey } from 'nostr-tools/pure'
import { SimplePool } from 'nostr-tools/pool'
import * as nip19 from 'nostr-tools/nip19'
import * as nip49 from 'nostr-tools/nip49'
import { bytesToHex, hexToBytes } from 'nostr-tools/utils'

export const WEB_BOOKMARK = 39701
export const DELETION = 5
export const RELAY_LIST = 10002

// Shared with the native app (relays.json at the repo root, read by both):
// bookmarks are published to WRITE_RELAYS plus the user's own write relays,
// and the app reads from all of them.
import relays from '../../relays.json' with { type: 'json' }

export const WRITE_RELAYS = relays.write
export const INDEXER_RELAYS = relays.indexers

/** NIP-B0 identifier: the URL without its scheme (WHATWG host + pathname + search + hash). */
export function webBookmarkIdentifier(url) {
  let u
  try {
    u = new URL(url.trim())
  } catch {
    throw new Error('Not a valid link')
  }
  if (u.protocol !== 'http:' && u.protocol !== 'https:') throw new Error('Only web pages (http/https) can be saved')
  return u.host + u.pathname + u.search + u.hash
}

export function webBookmarkTemplate(url, title, description, tags = [], now = Math.floor(Date.now() / 1000)) {
  const d = webBookmarkIdentifier(url)
  const out = [['d', d], ['published_at', String(now)]]
  if (title && title.trim()) out.push(['title', title.trim()])
  for (const t of tags) if (t && t.trim()) out.push(['t', t.trim()])
  return { kind: WEB_BOOKMARK, created_at: now, tags: out, content: (description || '').trim() }
}

export function deletionTemplate(event, now = Math.floor(Date.now() / 1000)) {
  const d = event.tags.find((t) => t[0] === 'd')?.[1] ?? ''
  return {
    kind: DELETION,
    created_at: now,
    tags: [['e', event.id], ['a', `${WEB_BOOKMARK}:${event.pubkey}:${d}`], ['k', String(WEB_BOOKMARK)]],
    content: '',
  }
}

/** Parses nsec1… or 64-char hex into secret key bytes. */
export function parseSecretKey(input) {
  const s = input.trim()
  if (s.startsWith('nsec1')) {
    const { type, data } = nip19.decode(s)
    if (type !== 'nsec') throw new Error('Not an nsec')
    return data
  }
  if (/^[0-9a-f]{64}$/i.test(s)) return hexToBytes(s.toLowerCase())
  throw new Error("That doesn't look like an nsec")
}

export function encryptKey(sk, passphrase) {
  return nip49.encrypt(sk, passphrase, 16)
}

export function decryptKey(ncryptsec, passphrase) {
  try {
    return nip49.decrypt(ncryptsec, passphrase)
  } catch {
    throw new Error('Wrong passphrase')
  }
}

export { bytesToHex, hexToBytes, getPublicKey, finalizeEvent, nip19 }

let pool
function getPool() {
  pool ??= new SimplePool()
  return pool
}

/** Publishes to all relays; resolves with the relays that accepted it. */
export async function publish(event, relays, timeoutMs = 8000) {
  const urls = [...new Set(relays)]
  const attempts = getPool().publish(urls, event)
  const results = await Promise.allSettled(
    attempts.map((p) => Promise.race([p, new Promise((_, rej) => setTimeout(() => rej(new Error('timeout')), timeoutMs))])),
  )
  const ok = urls.filter((_, i) => results[i].status === 'fulfilled')
  if (ok.length === 0) {
    const reason = results.find((r) => r.status === 'rejected')?.reason
    throw new Error(`No relay accepted the bookmark${reason ? ` (${reason.message || reason})` : ''}`)
  }
  return ok
}

/** The user's write relays from their NIP-65 list (falls back to defaults). */
export async function fetchWriteRelays(pubkey) {
  const events = await getPool().querySync([...INDEXER_RELAYS, ...WRITE_RELAYS], { kinds: [RELAY_LIST], authors: [pubkey], limit: 1 }, { maxWait: 5000 })
  const latest = events.sort((a, b) => b.created_at - a.created_at)[0]
  if (!latest) return []
  return latest.tags
    .filter((t) => t[0] === 'r' && t[1]?.startsWith('wss://') && t[2] !== 'read')
    .map((t) => t[1])
}
