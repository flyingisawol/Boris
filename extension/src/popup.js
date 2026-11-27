// Popup: opening it (toolbar click or ⌥⇧B) saves the current tab right away.

const api = globalThis.browser ?? globalThis.chrome

const $ = (id) => document.getElementById(id)
const send = (msg) =>
  api.runtime.sendMessage(msg).then((r) => {
    if (!r?.ok) throw new Error(r?.error || 'Something went wrong')
    return r.value
  })

function show(id) {
  for (const s of ['unlock', 'setup', 'result']) $(s).hidden = s !== id
}

function fail(message) {
  $('error').textContent = message
  $('error').hidden = false
}

async function currentPage() {
  const [tab] = await api.tabs.query({ active: true, currentWindow: true })
  if (!tab?.url) throw new Error('No page to save')
  let description
  try {
    const [res] = await api.scripting.executeScript({
      target: { tabId: tab.id },
      func: () =>
        document.querySelector('meta[property="og:description"]')?.content ||
        document.querySelector('meta[name="description"]')?.content ||
        '',
    })
    description = res?.result || undefined
  } catch {
    // Not scriptable (e.g. browser pages): save without a description.
  }
  return { url: tab.url, title: tab.title, description }
}

async function saveNow(pending) {
  show('result')
  $('state').textContent = 'Saving…'
  const page = pending || (await currentPage())
  $('title').textContent = page.title || page.url
  const { event, relays } = await send({ type: 'save', ...page })
  $('state').textContent = 'Saved to your reading list ✓'
  $('state').classList.add('ok')
  $('meta').textContent = `Published to ${relays} relay${relays === 1 ? '' : 's'}`
  const undo = $('undo')
  undo.hidden = false
  undo.onclick = async () => {
    undo.disabled = true
    try {
      await send({ type: 'undo', event })
      $('state').textContent = 'Removed'
      $('state').classList.remove('ok')
      $('meta').textContent = ''
      undo.hidden = true
    } catch (e) {
      fail(e.message)
      undo.disabled = false
    }
  }
}

async function main() {
  const st = await send({ type: 'status' })
  if (!st.configured) {
    show('setup')
    $('open-options').onclick = () => api.runtime.openOptionsPage()
    return
  }
  if (!st.unlocked) {
    show('unlock')
    $('passphrase').focus()
    $('unlock-form').onsubmit = async (e) => {
      e.preventDefault()
      $('error').hidden = true
      try {
        await send({ type: 'unlock', passphrase: $('passphrase').value })
        await saveNow(st.pending)
      } catch (err) {
        fail(err.message)
      }
    }
    return
  }
  await saveNow(st.pending)
}

main().catch((e) => fail(e.message))
