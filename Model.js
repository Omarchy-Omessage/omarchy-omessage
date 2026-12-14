.pragma library

var MAX_MESSAGE_BYTES = 16 * 1024
var GROUP_WINDOW_SECS = 180

function findConversation(list, peer) {
  if (!list || !peer) return null
  for (var i = 0; i < list.length; i++) if (list[i].peer === peer) return list[i]
  return null
}

function indexOfPeer(list, peer) {
  if (!list || !peer) return -1
  for (var i = 0; i < list.length; i++) if (list[i].peer === peer) return i
  return -1
}

function shortNpub(npub) {
  var s = String(npub || "")
  return s.length > 16 ? s.slice(0, 10) + "…" + s.slice(-4) : s
}

function oneLine(text) {
  return String(text || "").replace(/\s+/g, " ").trim()
}

function utf8ByteLength(text) {
  var s = String(text || "")
  var bytes = 0
  for (var i = 0; i < s.length; i++) {
    var code = s.charCodeAt(i)
    if (code <= 0x7f) {
      bytes += 1
    } else if (code <= 0x7ff) {
      bytes += 2
    } else if (code >= 0xd800 && code <= 0xdbff && i + 1 < s.length) {
      var next = s.charCodeAt(i + 1)
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4
        i++
      } else {
        bytes += 3
      }
    } else {
      bytes += 3
    }
  }
  return bytes
}

function isSameCalendarDay(a, b) {
  return a.getFullYear() === b.getFullYear()
    && a.getMonth() === b.getMonth()
    && a.getDate() === b.getDate()
}

function stamp(ts, loc) {
  if (!ts) return ""
  var d = new Date(ts * 1000)
  var now = new Date()
  if (loc) {
    return isSameCalendarDay(d, now)
      ? d.toLocaleTimeString(loc, "HH:mm")
      : d.toLocaleString(loc, "d MMM HH:mm")
  }
  return isSameCalendarDay(d, now)
    ? Qt.formatTime(d, "HH:mm")
    : Qt.formatDateTime(d, "d MMM HH:mm")
}

function dayLabel(ts, loc) {
  if (!ts) return ""
  var d = new Date(ts * 1000)
  var now = new Date()
  if (isSameCalendarDay(d, now)) return "Today"
  var yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1)
  if (isSameCalendarDay(d, yesterday)) return "Yesterday"
  var fmt = d.getFullYear() === now.getFullYear() ? "ddd, d MMM" : "d MMM yyyy"
  return loc ? d.toLocaleDateString(loc, fmt) : Qt.formatDate(d, fmt)
}

function statusLabel(status) {
  if (status === "sending") return "sending…"
  if (status === "failed") return "not delivered · retry"
  return "sent"
}

function formatSats(n) {
  var v = Math.max(0, Math.floor(Number(n) || 0))
  return String(v).replace(/\B(?=(\d{3})+(?!\d))/g, ",")
}

function isBolt11(s) {
  var t = String(s || "").trim().toLowerCase().replace(/^lightning:/, "")
  return /^(lnbcrt|lntbs|lnbc|lntb)[0-9a-z]{16,}$/.test(t)
}

function extractInvoice(text) {
  var m = String(text || "").match(/(?:lightning:)?((?:lnbcrt|lntbs|lnbc|lntb)[0-9a-z]{16,})/i)
  return m ? m[1].toLowerCase() : ""
}

function bolt11AmountSats(invoice) {
  var inv = String(invoice || "").trim().toLowerCase().replace(/^lightning:/, "")
  var sep = inv.lastIndexOf("1")
  if (sep < 4) return 0
  var hrp = inv.slice(0, sep)
  var rest = hrp.replace(/^(lnbcrt|lntbs|lnbc|lntb)/, "")
  if (rest === hrp || rest.length === 0) return 0
  var last = rest.charAt(rest.length - 1)
  var mult = /[a-z]/.test(last) ? last : ""
  var digits = mult ? rest.slice(0, -1) : rest
  if (!/^[0-9]+$/.test(digits)) return 0
  var n = Number(digits)
  if (!isFinite(n) || n <= 0) return 0
  var msats = 0
  if (mult === "") msats = n * 100000000000
  else if (mult === "m") msats = n * 100000000
  else if (mult === "u") msats = n * 100000
  else if (mult === "n") msats = n * 100
  else if (mult === "p") {
    if (n % 10 !== 0) return 0
    msats = n / 10
  } else return 0
  var sats = Math.floor(msats / 1000)
  return sats > 0 ? sats : 0
}

// Enrich a conversation's messages with day dividers and burst grouping so
// consecutive messages from the same sender within 3 minutes cluster cleanly.
function buildThreadItems(messages, loc) {
  if (!messages || messages.length === 0) return []
  var out = []
  for (var i = 0; i < messages.length; i++) {
    var cur = messages[i]
    var prev = i > 0 ? messages[i - 1] : null
    var next = i + 1 < messages.length ? messages[i + 1] : null
    var curDate = cur.ts ? new Date(cur.ts * 1000) : null
    var prevDate = prev && prev.ts ? new Date(prev.ts * 1000) : null
    var nextDate = next && next.ts ? new Date(next.ts * 1000) : null

    var showDay = !!curDate && (!prevDate || !isSameCalendarDay(curDate, prevDate))
    var groupedWithPrev = !!prev && !showDay
      && prev.out === cur.out
      && Math.abs((cur.ts || 0) - (prev.ts || 0)) <= GROUP_WINDOW_SECS
    var groupedWithNext = !!next && !!curDate && !!nextDate
      && isSameCalendarDay(curDate, nextDate)
      && next.out === cur.out
      && Math.abs((next.ts || 0) - (cur.ts || 0)) <= GROUP_WINDOW_SECS
    var showMeta = cur.status === "failed" || cur.status === "sending" || !groupedWithNext

    out.push({
      id: cur.id,
      out: cur.out,
      text: cur.text,
      ts: cur.ts,
      status: cur.status,
      showDay: showDay,
      dayLabel: showDay ? dayLabel(cur.ts, loc) : "",
      groupedWithPrev: groupedWithPrev,
      showMeta: showMeta
    })
  }
  return out
}

function filterConversations(list, query) {
  if (!list) return []
  var q = String(query || "").trim().toLowerCase()
  if (q === "") return list
  return list.filter(function(c) {
    if ((c.name || "").toLowerCase().indexOf(q) >= 0) return true
    if ((c.nickname || "").toLowerCase().indexOf(q) >= 0) return true
    if ((c.nip05 || "").toLowerCase().indexOf(q) >= 0) return true
    if ((c.peer || "").toLowerCase().indexOf(q) >= 0) return true
    if (c.last && (c.last.text || "").toLowerCase().indexOf(q) >= 0) return true
    return false
  })
}

// Apply an incremental "update" from omessaged to the last snapshot: replace
// the conversations it carries, then order (and drop) by `update.order`.
function mergeUpdate(snap, update) {
  var byPeer = {}
  var old = snap && snap.conversations ? snap.conversations : []
  for (var i = 0; i < old.length; i++) byPeer[old[i].peer] = old[i]
  var changed = update.conversations || []
  for (var j = 0; j < changed.length; j++) byPeer[changed[j].peer] = changed[j]
  var order = update.order || []
  var list = []
  for (var k = 0; k < order.length; k++) if (byPeer[order[k]]) list.push(byPeer[order[k]])
  var out = {}
  for (var key in update) out[key] = update[key]
  out.type = "snapshot"
  out.conversations = list
  delete out.order
  return out
}
