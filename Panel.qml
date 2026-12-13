import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "Model.js" as Model

// Omessage chat panel. Talks to the omessaged helper (installed by
// install.sh as a systemd --user service): `omessaged watch` streams JSON
// snapshots, and actions go to `omessaged rpc` as one JSON line on stdin, so
// message text and contacts never appear in any process's arguments.
Panel {
  id: root
  moduleName: "io.github.omarchy-omessage.omessage"
  manageIpc: false

  readonly property string pluginVersion: "0.1.2"

  property var anchorItem: null
  property var hostWidget: null
  readonly property var barIdentity: hostWidget || root

  // ---- helper wiring
  readonly property string dataHome: {
    var x = Quickshell.env("XDG_DATA_HOME")
    return x && x.length > 0 ? x : Quickshell.env("HOME") + "/.local/share"
  }
  readonly property string helperBin: dataHome + "/omessage/bin/omessaged"
  readonly property string pluginDir: decodeURIComponent(String(Qt.resolvedUrl(".")).replace(/^file:\/\//, "").replace(/\/$/, ""))

  property bool installed: true
  property bool online: false
  property var snap: null
  property string myNpub: ""
  readonly property string helperVersion: snap && snap.version ? String(snap.version) : ""
  readonly property bool versionMismatch: root.online && root.helperVersion !== "" && root.helperVersion !== root.pluginVersion
  readonly property var conversations: snap && snap.conversations ? snap.conversations : []
  readonly property var relaysList: snap && snap.relays ? snap.relays : []
  readonly property var inboxRelays: snap && snap.inboxRelays ? snap.inboxRelays : []
  readonly property int unread: snap ? (snap.unread || 0) : 0
  readonly property int relaysConnected: snap ? (snap.connected || 0) : 0
  readonly property int relaysTotal: relaysList.length

  // ---- view state
  property string selectedPeer: ""
  property string mode: "chat"          // chat | new | relays
  property string searchQuery: ""
  property string statusText: ""
  property bool statusError: false
  property bool confirmBackup: false
  property bool confirmBlock: false
  property bool confirmDelete: false
  property bool renaming: false
  property var drafts: ({})
  property bool _syncingDraft: false
  property string _lastFocusedPeer: "__unset__"

  readonly property var formatLocaleObj: Qt.locale(Commons.I18n.formatLocale)
  readonly property var selected: Model.findConversation(conversations, selectedPeer)
  readonly property var filteredConversations: Model.filterConversations(conversations, searchQuery)
  // Message requests (senders not in your contacts) are listed apart, under
  // a "Requests" header, and can only be accepted, blocked or deleted.
  readonly property var contacts: filteredConversations.filter(function(c) { return !c.request })
  readonly property var requests: filteredConversations.filter(function(c) { return c.request })
  readonly property var navigable: contacts.concat(requests)
  readonly property var sidebarItems: requests.length === 0 ? contacts
    : contacts.concat([{
        header: true,
        peer: "",
        label: "Requests · " + Commons.I18n.formatNumber(requests.length)
      }]).concat(requests)
  readonly property int requestCount: snap ? (snap.requests || 0) : 0
  readonly property bool selectedIsRequest: !!selected && selected.request === true
  readonly property int selectedIndex: Model.indexOfPeer(sidebarItems, selectedPeer)
  readonly property var threadItems: Model.buildThreadItems(
    root.selected ? root.selected.messages : [],
    root.formatLocaleObj
  )

  readonly property color fg: Commons.Color.popups.text
  readonly property color accent: Commons.Color.accent
  readonly property color dim: Qt.rgba(fg.r, fg.g, fg.b, 0.55)
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family

  function resetTransientState() {
    root.confirmBackup = false
    root.confirmBlock = false
    root.confirmDelete = false
    root.renaming = false
  }

  function open() {
    root.controller.show()
    root.markSelectedRead()
    root.syncFocus()
    Qt.callLater(root.syncComposeDraft)
    Qt.callLater(root.focusDefault)
  }
  function openFromHotkey() { open() }
  function close() {
    root.resetTransientState()
    root.controller.hide()
    root.syncFocus()
  }
  function switchPanel(direction) {
    if (root.bar && typeof root.bar.switchPanelFrom === "function")
      return root.bar.switchPanelFrom(root.barIdentity, direction)
    return false
  }

  onOpenedChanged: syncFocus()
  onOnlineChanged: {
    if (!online) root._lastFocusedPeer = "__unset__"
    syncFocus()
  }
  onModeChanged: {
    root.confirmBlock = false
    root.confirmDelete = false
    root.renaming = false
    syncFocus()
  }
  onSelectedPeerChanged: {
    root.confirmBlock = false
    root.confirmDelete = false
    root.renaming = false
    syncComposeDraft()
    syncFocus()
  }

  function syncFocus() {
    if (!root.online) return
    var target = (root.opened && root.mode === "chat" && root.selected && !root.selectedIsRequest)
      ? root.selectedPeer : ""
    if (target === root._lastFocusedPeer) return
    root._lastFocusedPeer = target
    fastCall({ cmd: "focus", peer: target })
  }

  function getDraft(peer) {
    if (!peer || !root.drafts) return ""
    return root.drafts[peer] || ""
  }

  function setDraft(peer, text) {
    if (!peer) return
    var next = ({})
    var cur = root.drafts || ({})
    for (var k in cur) next[k] = cur[k]
    if (text && text.length > 0) next[peer] = text
    else delete next[peer]
    root.drafts = next
  }

  function syncComposeDraft() {
    var c = panel.loadedContent
    if (!c || !c.composeField) return
    root._syncingDraft = true
    c.composeField.text = root.getDraft(root.selectedPeer)
    c.composeField.cursorPosition = c.composeField.text.length
    root._syncingDraft = false
  }

  function focusDefault() {
    var c = panel.loadedContent
    if (!c) return
    if (root.mode === "new") c.newField.forceActiveFocus()
    else if (root.renaming) c.renameField.forceActiveFocus()
    else if (root.mode === "chat" && root.selected && !root.selectedIsRequest) c.composeField.forceActiveFocus()
    else c.forceActiveFocus()
  }

  function focusSearch() {
    var c = panel.loadedContent
    if (!c || !c.searchField) return
    c.searchField.forceActiveFocus()
    c.searchField.selectAll()
  }

  function flash(text, isError) {
    root.statusText = text
    root.statusError = !!isError
    statusTimer.restart()
  }

  // ---- snapshot stream
  function ingest(line) {
    var msg
    try { msg = JSON.parse(line) } catch (e) { return }
    if (msg.type === "update") msg = Model.mergeUpdate(root.snap, msg)
    if (msg.type === "snapshot") {
      root.snap = msg
      root.online = true
      root.installed = true
      root.myNpub = msg.me ? msg.me.npub : root.myNpub
      var still = Model.findConversation(msg.conversations, root.selectedPeer)
      if (!still && root.mode !== "new") {
        var first = msg.conversations.filter(function(c) { return !c.request })[0] || msg.conversations[0]
        root.selectedPeer = first ? first.peer : ""
      }
      if (root.opened) {
        root.markSelectedRead()
        root.syncFocus()
      }
    } else if (msg.type === "offline") {
      root.online = false
      if (msg.npub) root.myNpub = msg.npub
    }
  }

  Process {
    id: watchProc
    command: [root.helperBin, "watch"]
    running: false
    stdout: SplitParser {
      onRead: function(data) { root.ingest(data) }
    }
    onExited: function(code, status) {
      root.online = false
      restartTimer.start()
    }
  }

  Process {
    id: probeProc
    command: ["test", "-x", root.helperBin]
    onExited: function(code, status) {
      root.installed = code === 0
      if (root.installed) watchProc.running = true
      else restartTimer.start()
    }
  }

  Timer {
    id: restartTimer
    interval: 4000
    onTriggered: probeProc.running = true
  }

  Timer {
    id: statusTimer
    interval: 6000
    onTriggered: {
      root.statusText = ""
      root.confirmBackup = false
      root.confirmBlock = false
      root.confirmDelete = false
    }
  }

  // Clipboard copy via stdin so message text and npubs never appear in argv.
  Process {
    id: copyProc
    property string payload: ""
    command: ["wl-copy", "--type", "text/plain"]
    onStarted: {
      if (stdinEnabled) {
        write(payload)
        payload = ""
        stdinEnabled = false
      }
    }
  }

  function copyToClipboard(text, message) {
    if (!text) return
    copyProc.running = false
    copyProc.payload = String(text)
    copyProc.stdinEnabled = true
    copyProc.running = true
    if (message) flash(message, false)
  }

  Component.onCompleted: probeProc.running = true

  // ---- RPC queues: network actions (send/retry/add) never block fast local
  // actions (read/read_all/focus/rename/accept/block/delete).
  property var queue: []
  property var fastQueue: []

  function call(req, done) { enqueue(false, { req: req, args: [root.helperBin, "rpc"], done: done || null }) }
  function fastCall(req, done) { enqueue(true, { req: req, args: [root.helperBin, "rpc"], done: done || null }) }
  function runLocal(args, done) { enqueue(true, { req: null, args: [root.helperBin].concat(args), done: done || null }) }

  function enqueue(isFast, job) {
    if (!root.installed) { flash("Omessage helper is not installed", true); return }
    if (isFast) {
      var fq = root.fastQueue.slice()
      fq.push(job)
      root.fastQueue = fq
      if (!fastProc.running) runNextFast()
    } else {
      var q = root.queue.slice()
      q.push(job)
      root.queue = q
      if (!actionProc.running) runNext()
    }
  }

  function runNext() {
    if (root.queue.length === 0) return
    var q = root.queue.slice()
    actionProc.current = q.shift()
    root.queue = q
    actionProc.command = actionProc.current.args
    actionProc.running = true
  }

  function runNextFast() {
    if (root.fastQueue.length === 0) return
    var q = root.fastQueue.slice()
    fastProc.current = q.shift()
    root.fastQueue = q
    fastProc.command = fastProc.current.args
    fastProc.running = true
  }

  Process {
    id: actionProc
    property var current: null
    stdinEnabled: true
    onStarted: {
      if (actionProc.current && actionProc.current.req)
        actionProc.write(JSON.stringify(actionProc.current.req) + "\n")
    }
    stdout: StdioCollector {
      id: actionOut
      waitForEnd: true
    }
    onExited: function(code, status) {
      var result = {}
      try { result = JSON.parse(String(actionOut.text || "").trim().split("\n").pop()) } catch (e) { result = {} }
      if (result.ok === false && result.error) root.flash(result.error, true)
      var job = actionProc.current
      actionProc.current = null
      if (job && job.done) job.done(result, code)
      Qt.callLater(root.runNext)
    }
  }

  Process {
    id: fastProc
    property var current: null
    stdinEnabled: true
    onStarted: {
      if (fastProc.current && fastProc.current.req)
        fastProc.write(JSON.stringify(fastProc.current.req) + "\n")
    }
    stdout: StdioCollector {
      id: fastOut
      waitForEnd: true
    }
    onExited: function(code, status) {
      var result = {}
      try { result = JSON.parse(String(fastOut.text || "").trim().split("\n").pop()) } catch (e) { result = {} }
      var job = fastProc.current
      fastProc.current = null
      if (result.ok === false && result.error) {
        var cmd = job && job.req ? job.req.cmd : ""
        var silentFallback = cmd === "focus"
          || (cmd === "read_all" && String(result.error).indexOf("unknown command") >= 0)
        if (!silentFallback) root.flash(result.error, true)
      }
      if (job && job.done) job.done(result, code)
      Qt.callLater(root.runNextFast)
    }
  }

  // ---- actions
  function select(peer) {
    var c = panel.loadedContent
    if (c && c.composeField && root.selectedPeer && root.selectedPeer !== peer)
      root.setDraft(root.selectedPeer, c.composeField.text)
    root.mode = "chat"
    root.selectedPeer = peer
    root.syncComposeDraft()
    root.markSelectedRead()
    Qt.callLater(root.focusDefault)
  }

  function moveSelection(delta) {
    var list = root.navigable
    if (list.length === 0) return
    var cur = Model.indexOfPeer(list, root.selectedPeer)
    var i = cur < 0 ? 0 : cur + delta
    i = Math.max(0, Math.min(list.length - 1, i))
    root.select(list[i].peer)
  }

  function markSelectedRead() {
    if (root.selected && root.selected.unread > 0) fastCall({ cmd: "read", who: root.selected.peer })
  }

  function markAllRead() {
    if (root.unread <= 0) return
    fastCall({ cmd: "read_all" }, function(result) {
      // Fallback for an older running omessaged before read_all existed.
      if (result.ok === false && String(result.error || "").indexOf("unknown command") >= 0) {
        for (var i = 0; i < root.conversations.length; i++)
          if (root.conversations[i].unread > 0 && !root.conversations[i].request)
            fastCall({ cmd: "read", who: root.conversations[i].peer })
      }
    })
  }

  function send(text) {
    var body = String(text || "")
    if (body.trim() === "" || !root.selected) return false
    if (!root.online) {
      flash("Cannot send while helper is offline", true)
      return false
    }
    var byteLen = Model.utf8ByteLength(body)
    if (byteLen > Model.MAX_MESSAGE_BYTES) {
      flash("Message is too long (" + Commons.I18n.formatNumber(byteLen) + " bytes; 16 KiB limit)", true)
      return false
    }
    var peer = root.selected.peer
    root.setDraft(peer, "")
    call({ cmd: "send", to: peer, text: body }, function(result) {
      if (result.status === "failed") {
        root.flash("Not delivered: no relay accepted the message", true)
      } else if (result.ok === false && !result.status) {
        // Rejected before storing (e.g. daemon restarted mid-send): restore draft.
        if (root.getDraft(peer) === "") {
          root.setDraft(peer, body)
          if (root.selectedPeer === peer) root.syncComposeDraft()
        }
      }
    })
    return true
  }

  function acceptRequest(peer) {
    fastCall({ cmd: "accept", who: peer }, function(result) {
      if (result.ok) root.flash("Accepted. You can reply now.", false)
    })
  }

  function blockSender(peer, requireConfirm) {
    if (requireConfirm && !root.confirmBlock) {
      root.confirmBlock = true
      root.confirmDelete = false
      flash("Click Block again to delete this chat and drop future messages.", false)
      return
    }
    root.confirmBlock = false
    fastCall({ cmd: "block", who: peer }, function(result) {
      if (result.ok) root.flash("Blocked. Their messages will be dropped (unblock: omessaged unblock <npub>).", false)
    })
  }

  function deleteConversation(peer, requireConfirm) {
    if (requireConfirm && !root.confirmDelete) {
      root.confirmDelete = true
      root.confirmBlock = false
      flash("Click Delete again to remove this conversation locally.", false)
      return
    }
    root.confirmDelete = false
    fastCall({ cmd: "delete", who: peer }, function(result) {
      if (result.ok) root.flash("Conversation deleted.", false)
    })
  }

  function startRename() {
    if (!root.selected || root.selectedIsRequest) return
    root.renaming = true
    var c = panel.loadedContent
    if (c && c.renameField) {
      c.renameField.text = root.selected.nickname || root.selected.name || ""
      c.renameField.forceActiveFocus()
      c.renameField.selectAll()
    }
  }

  function submitRename(newName) {
    if (!root.selected) { root.renaming = false; return }
    var peer = root.selected.peer
    var cleaned = String(newName || "").trim()
    root.renaming = false
    fastCall({ cmd: "rename", who: peer, name: cleaned }, function(result) {
      if (result.ok) root.flash(cleaned ? "Renamed to " + cleaned : "Nickname cleared.", false)
      Qt.callLater(root.focusDefault)
    })
  }

  function retry(id) {
    call({ cmd: "retry", id: id }, function(result) {
      if (result.status === "failed") root.flash("Still not delivered: no relay accepted the message", true)
    })
  }

  function newChat() {
    root.mode = "new"
    if (!root.opened) root.open()
    Qt.callLater(root.focusDefault)
  }

  function toggleRelays() {
    root.mode = root.mode === "relays" ? "chat" : "relays"
    Qt.callLater(root.focusDefault)
  }

  function startChat(who, name) {
    var target = String(who || "").trim()
    if (target === "") return
    root.flash("Looking up " + target + "…", false)
    var req = { cmd: "add", who: target }
    if (String(name || "").trim() !== "") req.name = String(name).trim()
    call(req, function(result) {
      if (result.ok) {
        root.flash("", false)
        root.select(result.npub)
        var c = panel.loadedContent
        if (c) { c.newField.text = ""; c.nameField.text = "" }
      }
    })
  }

  function copyNpub() {
    if (!root.myNpub) return
    copyToClipboard(root.myNpub, "Your npub is on the clipboard. Share it so people can message you.")
  }

  function copyPeerNpub() {
    if (!root.selected) return
    copyToClipboard(root.selected.peer, "Copied " + root.selected.name + "'s npub.")
  }

  function copyMessage(text) {
    if (!text) return
    copyToClipboard(text, "Message copied to clipboard.")
  }

  function backupKey() {
    if (!root.confirmBackup) {
      root.confirmBackup = true
      flash("Click Back up key again to save your secret key to a private file in your home folder.", false)
      return
    }
    root.confirmBackup = false
    runLocal(["export-key"], function(result) {
      if (result.ok) flash("Secret key saved to " + result.path + " (mode 600). Anyone with it can read your messages.", false)
    })
  }

  // Single-quote a string for a POSIX shell.
  function shellQuote(s) { return "'" + String(s).replace(/'/g, "'\\''") + "'" }

  function installHelper() {
    Quickshell.execDetached(["omarchy-launch-floating-terminal-with-presentation", "bash " + shellQuote(root.pluginDir + "/install.sh")])
    flash("Running helper installer in a terminal…", false)
  }

  // ---- UI
  KeyboardPanel {
    id: panel
    anchorItem: root.anchorItem
    owner: root.barIdentity
    bar: root.bar
    open: root.opened
    focusTarget: panel.loadedContent
    contentWidth: panel.fittedContentWidth(Style.space(720))
    contentHeight: panel.fittedContentHeight(Style.space(480))

    content: PanelKeyCatcher {
      id: keys
      property alias composeField: composeField
      property alias newField: newField
      property alias nameField: nameField
      property alias searchField: searchField
      property alias renameField: renameField
      anchors.fill: parent
      implicitHeight: Style.space(480)
      blocked: composeField.activeFocus || newField.activeFocus || nameField.activeFocus
        || searchField.activeFocus || renameField.activeFocus
      onCloseRequested: {
        if (root.mode !== "chat") root.mode = "chat"
        else root.close()
      }
      onTabRequested: function(direction) { root.switchPanel(direction) }
      onMoveRequested: function(dx, dy) { if (dy !== 0) root.moveSelection(dy) }
      onActivateRequested: root.focusDefault()
      onTextKey: function(t, modifiers) {
        if (t === "n" || t === "N") root.newChat()
        else if (t === "i") root.focusDefault()
        else if (t === "/") root.focusSearch()
        else if (t === "c" || t === "C") root.copyNpub()
        else if (t === "r" || t === "R") root.toggleRelays()
      }

      Component.onCompleted: Qt.callLater(root.syncComposeDraft)

      function fieldKeys(event) {
        if (event.key === Qt.Key_Escape) {
          if (root.renaming) root.renaming = false
          else if (root.mode !== "chat") root.mode = "chat"
          keys.forceActiveFocus()
          event.accepted = true
        } else if ((event.modifiers & Qt.ControlModifier) && event.key === Qt.Key_N) {
          root.newChat(); event.accepted = true
        } else if ((event.modifiers & Qt.ControlModifier) && event.key === Qt.Key_F) {
          root.focusSearch(); event.accepted = true
        } else if ((event.modifiers & Qt.ControlModifier) && (event.key === Qt.Key_J || event.key === Qt.Key_Down)) {
          root.moveSelection(1); event.accepted = true
        } else if ((event.modifiers & Qt.ControlModifier) && (event.key === Qt.Key_K || event.key === Qt.Key_Up)) {
          root.moveSelection(-1); event.accepted = true
        }
      }

      Column {
        anchors.fill: parent
        spacing: Style.space(8)

        // Header
        Item {
          id: header
          width: parent.width
          height: Math.max(title.implicitHeight, npubButton.implicitHeight, relayButton.implicitHeight)

          Text {
            id: title
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            text: "󰍡  Omessage"
            textFormat: Text.PlainText
            color: root.fg
            font.family: root.fontFamily
            font.pixelSize: Style.font.heading
            font.bold: true
          }

          Row {
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(6)

            Button {
              id: updateButton
              visible: root.versionMismatch
              text: "Update helper"
              iconText: "󰚰"
              active: true
              fontFamily: root.fontFamily
              fontSize: Style.font.bodySmall
              tooltipText: "Helper is v" + root.helperVersion + ", plugin is v" + root.pluginVersion
              onClicked: root.installHelper()
            }

            Button {
              id: relayButton
              text: !root.installed ? "helper not installed"
                : (!root.online ? "● offline"
                  : "● " + Commons.I18n.formatNumber(root.relaysConnected) + "/" + Commons.I18n.formatNumber(root.relaysTotal) + " relays")
              foreground: root.online && root.relaysConnected > 0 ? root.accent : Commons.Color.urgent
              selected: root.mode === "relays"
              fontFamily: root.fontFamily
              fontSize: Style.font.bodySmall
              tooltipText: "Inspect relay connections (r)"
              onClicked: root.toggleRelays()
            }

            Button {
              id: npubButton
              visible: root.myNpub !== ""
              text: Model.shortNpub(root.myNpub)
              iconText: "󰆏"
              fontFamily: root.fontFamily
              tooltipText: "Copy your npub (c)"
              onClicked: root.copyNpub()
            }
          }
        }

        Rectangle { width: parent.width; height: 1; color: Qt.rgba(root.fg.r, root.fg.g, root.fg.b, 0.15) }

        // Body
        Row {
          id: body
          width: parent.width
          height: parent.height - header.height - footer.height - Style.space(8) * 4 - 2
          spacing: Style.space(10)

          // Conversation list
          Column {
            id: sidebar
            width: Style.space(220)
            height: parent.height
            spacing: Style.space(6)

            Button {
              id: newButton
              width: parent.width
              text: "New chat"
              iconText: "󰐕"
              leftAlign: true
              selected: root.mode === "new"
              fontFamily: root.fontFamily
              tooltipText: "Start a chat by npub or NIP-05 (n, Ctrl+N)"
              onClicked: root.newChat()
            }

            TextField {
              id: searchField
              visible: root.conversations.length > 0 || text !== ""
              width: parent.width
              verticalPadding: Style.space(4)
              placeholderText: "Filter chats… (/)"
              foreground: root.fg
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              onTextChanged: root.searchQuery = text
              Keys.onPressed: function(event) {
                if (event.key === Qt.Key_Escape) {
                  if (text !== "") text = ""
                  keys.forceActiveFocus()
                  event.accepted = true
                } else if (event.key === Qt.Key_Down || ((event.modifiers & Qt.ControlModifier) && event.key === Qt.Key_J)) {
                  root.moveSelection(1); event.accepted = true
                } else if (event.key === Qt.Key_Up || ((event.modifiers & Qt.ControlModifier) && event.key === Qt.Key_K)) {
                  root.moveSelection(-1); event.accepted = true
                } else if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
                  if (root.navigable.length > 0) root.select(root.navigable[0].peer)
                  event.accepted = true
                }
              }
            }

            ListView {
              id: convList
              width: parent.width
              height: parent.height - newButton.height - parent.spacing
                - (searchField.visible ? searchField.height + parent.spacing : 0)
              clip: true
              model: root.sidebarItems
              spacing: Style.space(2)
              boundsBehavior: Flickable.StopAtBounds
              currentIndex: root.selectedIndex

              delegate: Rectangle {
                required property var modelData
                required property int index
                width: convList.width
                readonly property bool isHeader: modelData.header === true
                height: isHeader ? headerText.implicitHeight + Style.space(14) : convCol.implicitHeight + Style.space(10)
                radius: Style.cornerRadius
                readonly property bool isSel: !isHeader && root.mode === "chat" && modelData.peer === root.selectedPeer
                color: isSel ? Qt.rgba(root.accent.r, root.accent.g, root.accent.b, 0.18)
                  : (!isHeader && convMouse.containsMouse ? Qt.rgba(root.fg.r, root.fg.g, root.fg.b, 0.06) : "transparent")

                Text {
                  id: headerText
                  visible: parent.isHeader
                  anchors.left: parent.left
                  anchors.leftMargin: Style.space(8)
                  anchors.bottom: parent.bottom
                  anchors.bottomMargin: Style.space(4)
                  text: modelData.label || ""
                  textFormat: Text.PlainText
                  color: root.dim
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.caption
                  font.bold: true
                }

                Column {
                  id: convCol
                  visible: !parent.isHeader
                  anchors.left: parent.left
                  anchors.right: badge.left
                  anchors.leftMargin: Style.space(8)
                  anchors.rightMargin: Style.space(6)
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(2)

                  Text {
                    width: parent.width
                    text: modelData.name || ""
                    textFormat: Text.PlainText
                    elide: Text.ElideRight
                    color: root.fg
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.body
                    font.bold: modelData.unread > 0
                  }
                  Text {
                    width: parent.width
                    text: modelData.last ? (modelData.last.out ? "You: " : "") + Model.oneLine(modelData.last.text) : "No messages yet"
                    textFormat: Text.PlainText
                    elide: Text.ElideRight
                    color: root.dim
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.caption
                  }
                }

                Rectangle {
                  id: badge
                  anchors.right: parent.right
                  anchors.rightMargin: Style.space(8)
                  anchors.verticalCenter: parent.verticalCenter
                  visible: !parent.isHeader && modelData.unread > 0
                  width: visible ? Math.max(height, badgeText.implicitWidth + Style.space(10)) : 0
                  height: badgeText.implicitHeight + Style.space(4)
                  radius: height / 2
                  color: root.accent
                  Text {
                    id: badgeText
                    anchors.centerIn: parent
                    text: Commons.I18n.formatNumber(modelData.unread || 0)
                    textFormat: Text.PlainText
                    color: Commons.Color.background
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.caption
                    font.bold: true
                  }
                }

                MouseArea {
                  id: convMouse
                  anchors.fill: parent
                  enabled: !parent.isHeader
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.select(modelData.peer)
                }
              }

              Text {
                anchors.centerIn: parent
                width: parent.width - Style.space(20)
                visible: convList.count === 0
                horizontalAlignment: Text.AlignHCenter
                wrapMode: Text.WordWrap
                text: !root.online ? ""
                  : (root.searchQuery.trim() !== "" ? "No matching chats."
                    : "No conversations yet.\nPress n to start one.")
                textFormat: Text.PlainText
                color: root.dim
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }
            }
          }

          Rectangle { width: 1; height: parent.height; color: Qt.rgba(root.fg.r, root.fg.g, root.fg.b, 0.15) }

          // Main area
          Item {
            id: main
            width: parent.width - sidebar.width - 1 - parent.spacing * 2
            height: parent.height

            // Helper missing or offline
            Column {
              anchors.centerIn: parent
              width: parent.width - Style.space(40)
              spacing: Style.space(10)
              visible: !root.online && root.mode === "chat"

              Text {
                width: parent.width
                horizontalAlignment: Text.AlignHCenter
                wrapMode: Text.WordWrap
                text: !root.installed
                  ? "The Omessage helper isn't installed yet. It keeps your key, talks to Nostr relays and stores messages on this device."
                  : "Connecting to the Omessage helper… If this persists, run: systemctl --user status omessaged"
                textFormat: Text.PlainText
                color: root.fg
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }
              Button {
                anchors.horizontalCenter: parent.horizontalCenter
                visible: !root.installed
                text: "Install helper"
                iconText: "󰏗"
                bordered: true
                fontFamily: root.fontFamily
                onClicked: root.installHelper()
              }
            }

            // Relay status view
            Column {
              anchors.fill: parent
              spacing: Style.space(10)
              visible: root.mode === "relays"

              Item {
                width: parent.width
                height: Math.max(relaysHeading.implicitHeight, relaysCloseBtn.implicitHeight)
                Text {
                  id: relaysHeading
                  anchors.left: parent.left
                  anchors.verticalCenter: parent.verticalCenter
                  text: "Relays (" + Commons.I18n.formatNumber(root.relaysConnected) + "/" + Commons.I18n.formatNumber(root.relaysTotal) + " connected)"
                  textFormat: Text.PlainText
                  color: root.fg
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.subtitle
                  font.bold: true
                }
                Button {
                  id: relaysCloseBtn
                  anchors.right: parent.right
                  anchors.verticalCenter: parent.verticalCenter
                  text: "Back"
                  fontFamily: root.fontFamily
                  onClicked: { root.mode = "chat"; keys.forceActiveFocus() }
                }
              }

              Text {
                width: parent.width
                wrapMode: Text.WordWrap
                text: "Configured in ~/.config/omessage/config.json. Relays tagged inbox advertise where others deliver NIP-17 messages to you."
                textFormat: Text.PlainText
                color: root.dim
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }

              ListView {
                width: parent.width
                height: parent.height - relaysHeading.implicitHeight - Style.space(66)
                clip: true
                spacing: Style.space(4)
                boundsBehavior: Flickable.StopAtBounds
                model: root.relaysList

                delegate: Rectangle {
                  required property var modelData
                  readonly property bool isConnected: modelData.status === "Connected"
                  readonly property bool isInbox: root.inboxRelays.indexOf(modelData.url) >= 0
                  width: ListView.view.width
                  height: relayRow.implicitHeight + Style.space(12)
                  radius: Style.cornerRadius
                  color: Qt.rgba(root.fg.r, root.fg.g, root.fg.b, 0.05)

                  Item {
                    id: relayRow
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.margins: Style.space(10)
                    implicitHeight: Math.max(relayUrlText.implicitHeight, relayStatusText.implicitHeight)

                    Text {
                      id: relayUrlText
                      anchors.left: parent.left
                      anchors.right: relayMetaRow.left
                      anchors.rightMargin: Style.space(8)
                      anchors.verticalCenter: parent.verticalCenter
                      text: modelData.url || ""
                      textFormat: Text.PlainText
                      elide: Text.ElideRight
                      color: root.fg
                      font.family: root.fontFamily
                      font.pixelSize: Style.font.bodySmall
                    }

                    Row {
                      id: relayMetaRow
                      anchors.right: parent.right
                      anchors.verticalCenter: parent.verticalCenter
                      spacing: Style.space(8)

                      Text {
                        visible: isInbox
                        text: "inbox"
                        textFormat: Text.PlainText
                        color: root.accent
                        font.family: root.fontFamily
                        font.pixelSize: Style.font.caption
                        font.bold: true
                      }

                      Text {
                        id: relayStatusText
                        text: "● " + (modelData.status || "unknown")
                        textFormat: Text.PlainText
                        color: isConnected ? root.accent : Commons.Color.urgent
                        font.family: root.fontFamily
                        font.pixelSize: Style.font.caption
                      }
                    }
                  }
                }
              }
            }

            // New chat form
            Column {
              anchors.left: parent.left
              anchors.right: parent.right
              anchors.top: parent.top
              anchors.topMargin: Style.space(20)
              spacing: Style.space(10)
              visible: root.mode === "new"

              Text {
                text: "New chat"
                textFormat: Text.PlainText
                color: root.fg
                font.family: root.fontFamily
                font.pixelSize: Style.font.title
                font.bold: true
              }
              Text {
                width: parent.width
                wrapMode: Text.WordWrap
                text: "Paste their npub (or a NIP-05 address like name@example.com). Messages are end-to-end encrypted with NIP-17 and travel through Nostr relays."
                textFormat: Text.PlainText
                color: root.dim
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }
              TextField {
                id: newField
                width: parent.width
                placeholderText: "npub1… or name@domain"
                foreground: root.fg
                font.family: root.fontFamily
                Keys.onPressed: function(event) { keys.fieldKeys(event) }
                onAccepted: root.startChat(newField.text, nameField.text)
              }
              TextField {
                id: nameField
                width: parent.width
                placeholderText: "Name (optional)"
                foreground: root.fg
                font.family: root.fontFamily
                Keys.onPressed: function(event) { keys.fieldKeys(event) }
                onAccepted: root.startChat(newField.text, nameField.text)
              }
              Row {
                spacing: Style.space(8)
                Button {
                  text: "Start chat"
                  iconText: "󰍩"
                  bordered: true
                  fontFamily: root.fontFamily
                  onClicked: root.startChat(newField.text, nameField.text)
                }
                Button {
                  text: "Cancel"
                  fontFamily: root.fontFamily
                  onClicked: { root.mode = "chat"; keys.forceActiveFocus() }
                }
              }
            }

            // Thread
            Item {
              anchors.fill: parent
              visible: root.online && root.mode === "chat"

              Text {
                anchors.centerIn: parent
                visible: !root.selected
                text: "Select a conversation or press n"
                textFormat: Text.PlainText
                color: root.dim
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              // Thread header with contact actions
              Item {
                id: threadHeader
                visible: !!root.selected
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: parent.top
                height: Math.max(threadTitle.implicitHeight, contactActions.implicitHeight)

                Text {
                  id: threadTitle
                  anchors.left: parent.left
                  anchors.right: contactActions.visible ? contactActions.left : parent.right
                  anchors.rightMargin: Style.space(8)
                  anchors.verticalCenter: parent.verticalCenter
                  text: root.selected ? root.selected.name + "   " + Model.shortNpub(root.selected.peer) : ""
                  textFormat: Text.PlainText
                  elide: Text.ElideRight
                  color: root.fg
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.subtitle
                  font.bold: true
                }

                Row {
                  id: contactActions
                  visible: !!root.selected && !root.selectedIsRequest
                  anchors.right: parent.right
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(2)

                  Button {
                    iconText: "󰆏"
                    fontFamily: root.fontFamily
                    horizontalPadding: Style.space(6)
                    verticalPadding: Style.space(3)
                    tooltipText: "Copy contact's npub"
                    onClicked: root.copyPeerNpub()
                  }
                  Button {
                    iconText: "󰏫"
                    active: root.renaming
                    fontFamily: root.fontFamily
                    horizontalPadding: Style.space(6)
                    verticalPadding: Style.space(3)
                    tooltipText: "Rename contact"
                    onClicked: root.renaming ? (root.renaming = false) : root.startRename()
                  }
                  Button {
                    iconText: "󰒃"
                    active: root.confirmBlock
                    foreground: root.confirmBlock ? Commons.Color.urgent : root.fg
                    fontFamily: root.fontFamily
                    horizontalPadding: Style.space(6)
                    verticalPadding: Style.space(3)
                    tooltipText: root.confirmBlock ? "Click again to block sender" : "Block sender"
                    onClicked: if (root.selected) root.blockSender(root.selected.peer, true)
                  }
                  Button {
                    iconText: "󰆴"
                    active: root.confirmDelete
                    foreground: root.confirmDelete ? Commons.Color.urgent : root.fg
                    fontFamily: root.fontFamily
                    horizontalPadding: Style.space(6)
                    verticalPadding: Style.space(3)
                    tooltipText: root.confirmDelete ? "Click again to delete conversation" : "Delete conversation locally"
                    onClicked: if (root.selected) root.deleteConversation(root.selected.peer, true)
                  }
                }
              }

              // Inline contact rename row
              Row {
                id: renameRow
                visible: !!root.selected && root.renaming
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: threadHeader.bottom
                anchors.topMargin: Style.space(6)
                spacing: Style.space(6)

                TextField {
                  id: renameField
                  width: parent.width - renameSaveBtn.implicitWidth - renameCancelBtn.implicitWidth - parent.spacing * 2
                  verticalPadding: Style.space(4)
                  placeholderText: "Nickname (leave blank to clear)"
                  foreground: root.fg
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.bodySmall
                  Keys.onPressed: function(event) { keys.fieldKeys(event) }
                  onAccepted: root.submitRename(renameField.text)
                }
                Button {
                  id: renameSaveBtn
                  text: "Save"
                  bordered: true
                  fontFamily: root.fontFamily
                  onClicked: root.submitRename(renameField.text)
                }
                Button {
                  id: renameCancelBtn
                  text: "Cancel"
                  fontFamily: root.fontFamily
                  onClicked: { root.renaming = false; root.focusDefault() }
                }
              }

              ListView {
                id: thread
                property bool pinToBottom: true
                visible: !!root.selected
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: renameRow.visible ? renameRow.bottom : threadHeader.bottom
                anchors.topMargin: Style.space(8)
                anchors.bottom: root.selectedIsRequest ? requestBar.top : composeField.top
                anchors.bottomMargin: Style.space(8)
                clip: true
                spacing: 0
                boundsBehavior: Flickable.StopAtBounds
                model: root.threadItems
                onContentYChanged: {
                  if (dragging || flicking)
                    pinToBottom = atYEnd || contentHeight <= height
                }
                onMovementEnded: pinToBottom = atYEnd || contentHeight <= height
                onCountChanged: if (pinToBottom) Qt.callLater(thread.positionViewAtEnd)
                onVisibleChanged: if (visible) {
                  pinToBottom = true
                  Qt.callLater(thread.positionViewAtEnd)
                }

                Connections {
                  target: root
                  function onSelectedPeerChanged() {
                    thread.pinToBottom = true
                    Qt.callLater(thread.positionViewAtEnd)
                  }
                }

                delegate: Item {
                  required property var modelData
                  readonly property real topGap: modelData.showDay
                    ? Style.space(8)
                    : (modelData.groupedWithPrev ? Style.space(2) : Style.space(6))
                  readonly property real dayHeight: modelData.showDay ? dayText.implicitHeight + Style.space(8) : 0
                  readonly property real metaHeight: modelData.showMeta ? stamp.implicitHeight + Style.space(2) : 0
                  width: thread.width
                  height: topGap + dayHeight + bubble.height + metaHeight

                  Text {
                    id: dayText
                    visible: modelData.showDay
                    anchors.horizontalCenter: parent.horizontalCenter
                    y: topGap
                    text: modelData.dayLabel || ""
                    textFormat: Text.PlainText
                    color: root.dim
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.caption
                    font.bold: true
                  }

                  Rectangle {
                    id: bubble
                    y: topGap + dayHeight
                    anchors.right: modelData.out ? parent.right : undefined
                    anchors.left: modelData.out ? undefined : parent.left
                    width: Math.min(thread.width * 0.78, msgText.implicitWidth + Style.space(20))
                    height: msgText.implicitHeight + Style.space(12)
                    radius: Math.max(Style.cornerRadius, Style.space(8))
                    color: modelData.out
                      ? Qt.rgba(root.accent.r, root.accent.g, root.accent.b, bubbleMouse.containsMouse ? 0.95 : 0.85)
                      : Qt.rgba(root.fg.r, root.fg.g, root.fg.b, bubbleMouse.containsMouse ? 0.16 : 0.10)

                    Text {
                      id: msgText
                      x: Style.space(10)
                      y: Style.space(6)
                      width: Math.min(implicitWidth, thread.width * 0.78 - Style.space(20))
                      text: modelData.text || ""
                      textFormat: Text.PlainText
                      wrapMode: Text.Wrap
                      color: modelData.out ? Commons.Color.background : root.fg
                      font.family: root.fontFamily
                      font.pixelSize: Style.font.body
                    }

                    MouseArea {
                      id: bubbleMouse
                      anchors.fill: parent
                      hoverEnabled: true
                      cursorShape: Qt.PointingHandCursor
                      acceptedButtons: Qt.LeftButton | Qt.RightButton
                      onClicked: root.copyMessage(modelData.text)
                    }
                  }

                  Text {
                    id: stamp
                    visible: modelData.showMeta
                    anchors.top: bubble.bottom
                    anchors.topMargin: Style.space(2)
                    anchors.right: modelData.out ? parent.right : undefined
                    anchors.left: modelData.out ? undefined : parent.left
                    text: Model.stamp(modelData.ts, root.formatLocaleObj) + (modelData.out ? "  " + Model.statusLabel(modelData.status) : "")
                    textFormat: Text.PlainText
                    color: modelData.status === "failed" ? Commons.Color.urgent : root.dim
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.caption
                    font.underline: retryMouse.enabled && retryMouse.containsMouse

                    MouseArea {
                      id: retryMouse
                      anchors.fill: parent
                      enabled: modelData.out && modelData.status === "failed"
                      hoverEnabled: true
                      cursorShape: Qt.PointingHandCursor
                      onClicked: root.retry(modelData.id)
                    }
                  }
                }
              }

              // Shown instead of the compose field for a message request.
              Column {
                id: requestBar
                visible: root.selectedIsRequest
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.bottom: parent.bottom
                spacing: Style.space(6)

                Text {
                  width: parent.width
                  wrapMode: Text.WordWrap
                  text: "Message request from someone who isn't in your contacts. Their profile name stays hidden until you accept."
                  textFormat: Text.PlainText
                  color: root.dim
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.bodySmall
                }
                Row {
                  spacing: Style.space(8)
                  Button {
                    text: "Accept"
                    iconText: "󰄬"
                    bordered: true
                    fontFamily: root.fontFamily
                    tooltipText: "Move to your conversations and reply"
                    onClicked: if (root.selected) root.acceptRequest(root.selected.peer)
                  }
                  Button {
                    text: "Block"
                    iconText: "󰒃"
                    fontFamily: root.fontFamily
                    tooltipText: "Delete and silently drop their future messages"
                    onClicked: if (root.selected) root.blockSender(root.selected.peer, false)
                  }
                  Button {
                    text: "Delete"
                    iconText: "󰆴"
                    fontFamily: root.fontFamily
                    tooltipText: "Delete this request (they can write again)"
                    onClicked: if (root.selected) root.deleteConversation(root.selected.peer, false)
                  }
                }
              }

              TextField {
                id: composeField
                visible: !!root.selected && !root.selectedIsRequest
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.bottom: parent.bottom
                placeholderText: "Message " + (root.selected ? root.selected.name : "") + "  (Enter to send)"
                foreground: root.fg
                font.family: root.fontFamily
                onTextChanged: {
                  if (!root._syncingDraft && root.selectedPeer)
                    root.setDraft(root.selectedPeer, text)
                }
                Keys.onPressed: function(event) { keys.fieldKeys(event) }
                onAccepted: if (root.send(composeField.text)) {
                  root._syncingDraft = true
                  composeField.text = ""
                  root._syncingDraft = false
                }
              }
            }
          }
        }

        // Footer
        Item {
          id: footer
          width: parent.width
          height: Math.max(statusLine.implicitHeight, backupButton.implicitHeight)

          Text {
            id: statusLine
            anchors.left: parent.left
            anchors.right: backupButton.left
            anchors.rightMargin: Style.space(10)
            anchors.verticalCenter: parent.verticalCenter
            text: root.statusText !== "" ? root.statusText
              : "n new · / filter · ↑↓ switch · i type · r relays · c copy npub"
            textFormat: Text.PlainText
            elide: Text.ElideRight
            color: root.statusError ? Commons.Color.urgent : root.dim
            font.family: root.fontFamily
            font.pixelSize: Style.font.caption
          }

          Button {
            id: backupButton
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            visible: root.myNpub !== ""
            text: root.confirmBackup ? "Confirm backup" : "Back up key"
            iconText: "󰌋"
            active: root.confirmBackup
            fontFamily: root.fontFamily
            tooltipText: "Save your secret key (nsec) to a private file"
            onClicked: root.backupKey()
          }
        }
      }
    }
  }
}
