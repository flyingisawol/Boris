// Background script (service worker in Chrome/Brave, event page in
// Firefox/LibreWolf): wires the extension logic to the real browser and
// relays. Popup and context menu both go through here, so a publish finishes
// even if the popup closes.

import { createBoris } from './core.js'
import { fetchWriteRelays, publish } from './nostr.js'

const api = globalThis.browser ?? globalThis.chrome
const boris = createBoris({ browser: api, publish, fetchWriteRelays })

api.runtime.onMessage.addListener((msg, _sender, reply) => {
  boris.handleMessage(msg).then(reply)
  return true // async reply
})

api.runtime.onInstalled.addListener((details) => boris.onInstalled(details))

api.contextMenus.onClicked.addListener((info, tab) => {
  boris.handleMenuClick(info, tab)
})
