// Options: import the key (nsec or ncryptsec), encrypt it with a passphrase.

import {
  WRITE_RELAYS,
  bytesToHex,
  decryptKey,
  encryptKey,
  fetchWriteRelays,
  getPublicKey,
  nip19,
  parseSecretKey,
} from './nostr.js'

const api = globalThis.browser ?? globalThis.chrome

const $ = (id) => document.getElementById(id)

function message(kind, text) {
  $('error').hidden = kind !== 'error'
  $('ok').hidden = kind !== 'ok'
  $(kind).textContent = text
}

async function render() {
  const { pubkey, relays } = await api.storage.local.get(['pubkey', 'relays'])
  $('account').hidden = !pubkey
  $('setup-section').querySelector('h2').textContent = pubkey ? 'Replace key' : 'Your key'
  if (pubkey) {
    $('npub').textContent = nip19.npubEncode(pubkey)
    const own = relays?.length ? relays : []
    const all = [...new Set([...own, ...WRITE_RELAYS])].map((r) => r.replace('wss://', ''))
    $('relays').textContent = `Bookmarks are published to ${all.length} relays (${own.length ? 'your write relays + ' : ''}the ones Boris reads): ${all.join(', ')}`
  }
}

// An ncryptsec is already encrypted: its own password is the passphrase.
$('secret').addEventListener('input', () => {
  const isEncrypted = $('secret').value.trim().startsWith('ncryptsec1')
  $('pass2-label').hidden = isEncrypted
})

$('setup-form').onsubmit = async (e) => {
  e.preventDefault()
  const secret = $('secret').value.trim()
  const pass = $('pass1').value
  try {
    let ncryptsec, sk
    if (secret.startsWith('ncryptsec1')) {
      sk = decryptKey(secret, pass)
      ncryptsec = secret
    } else {
      if (pass.length < 8) throw new Error('Use a passphrase of at least 8 characters')
      if (pass !== $('pass2').value) throw new Error("Passphrases don't match")
      sk = parseSecretKey(secret)
      $('save-key').textContent = 'Encrypting…'
      ncryptsec = encryptKey(sk, pass)
    }
    const pubkey = getPublicKey(sk)
    $('save-key').textContent = 'Finding your relays…'
    const relays = await fetchWriteRelays(pubkey).catch(() => [])
    await api.storage.local.set({ ncryptsec, pubkey, relays })
    await api.storage.session.set({ sk: bytesToHex(sk) })
    for (const id of ['secret', 'pass1', 'pass2']) $(id).value = ''
    message('ok', 'Key saved and unlocked. Press ⌥⇧B on any page to save it.')
    await render()
  } catch (err) {
    message('error', err.message)
  } finally {
    $('save-key').textContent = 'Save key'
  }
}

$('lock').onclick = async () => {
  await api.storage.session.remove('sk')
  message('ok', 'Locked. You will be asked for your passphrase next time you save.')
}

$('remove').onclick = async () => {
  if (!confirm('Remove your key from this browser?')) return
  await api.storage.local.remove(['ncryptsec', 'pubkey', 'relays'])
  await api.storage.session.remove('sk')
  message('ok', 'Key removed.')
  await render()
}

render()
