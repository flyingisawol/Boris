// node --test test/  — runs against the same module the extension bundles.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { writeFileSync } from 'node:fs'
import { generateSecretKey, verifyEvent } from 'nostr-tools/pure'
import {
  webBookmarkIdentifier, webBookmarkTemplate, deletionTemplate, parseSecretKey,
  encryptKey, decryptKey, finalizeEvent, getPublicKey, nip19, bytesToHex,
} from '../src/nostr.js'

test('identifier matches web Boris and the Rust core', () => {
  assert.equal(webBookmarkIdentifier('https://example.com'), 'example.com/')
  assert.equal(webBookmarkIdentifier('https://a.com:8443/x/y?q=1#frag'), 'a.com:8443/x/y?q=1#frag')
  assert.throws(() => webBookmarkIdentifier('ftp://a.com'))
})

test('template matches the Rust core byte for byte', () => {
  const t = webBookmarkTemplate('https://blog.example/post', ' A Post ', 'desc ', ['boris', ' '], 100)
  assert.deepEqual(t, {
    kind: 39701, created_at: 100, content: 'desc',
    tags: [['d', 'blog.example/post'], ['published_at', '100'], ['title', 'A Post'], ['t', 'boris']],
  })
})

test('sign, verify, delete; NIP-49 roundtrip; writes interop fixture', () => {
  const sk = generateSecretKey()
  const ev = finalizeEvent(webBookmarkTemplate('https://example.org/read-me?x=1', 'Read me', 'A thing to read'), sk)
  assert.ok(verifyEvent(ev))
  const del = finalizeEvent(deletionTemplate(ev), sk)
  assert.deepEqual(del.tags[1], ['a', `39701:${getPublicKey(sk)}:example.org/read-me?x=1`])
  const enc = encryptKey(sk, 'correct horse battery')
  assert.ok(enc.startsWith('ncryptsec1'))
  assert.equal(bytesToHex(decryptKey(enc, 'correct horse battery')), bytesToHex(sk))
  assert.throws(() => decryptKey(enc, 'wrong'))
  assert.equal(bytesToHex(parseSecretKey(nip19.nsecEncode(sk))), bytesToHex(sk))
  writeFileSync(new URL('../../crates/boris-core/tests/fixtures/extension_bookmark.json', import.meta.url), JSON.stringify({ bookmark: ev, deletion: del }, null, 2))
})
