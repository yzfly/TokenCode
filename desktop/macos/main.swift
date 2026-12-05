import Cocoa
import UserNotifications
import WebKit

let bridgeScript = """
(() => {
  const call = (name, value) => window.webkit.messageHandlers.tokencode.postMessage({ name, value });
  const listeners = [];
  window.__tokencodeCommand = (name, value) => { for (const l of listeners) l(name, value); };
  window.freehandDesktop = {
    platform: "darwin",
    pickFolder: () => call("pickFolder"),
    saveAs: (name) => call("saveAs", String(name)),
    lastFolder: () => call("lastFolder"),
    rememberFolder: (folder) => { call("rememberFolder", folder === null ? null : String(folder)); },
    attention: () => { call("attention"); },
    focus: () => { call("focus"); },
    notify: (title, body, id) => { call("notify", { title: String(title || ""), body: String(body || ""), id: String(id || "") }); },
    onCommand: (listener) => { listeners.push(listener); },
  };
  // the window has no title bar: it is moved by the page's top edges
  addEventListener("mousedown", (event) => {
    if (event.button !== 0 || !event.target.closest) return;
    if (!event.target.closest(".drag, #head, #drawer > header")) return;
    if (event.target.closest("button, a, input, select, textarea, h1, [role=button], dialog, .pop")) return;
    if (document.querySelector("dialog[open], body > .pop")) return;
    call(event.detail === 2 ? "zoom" : "drag");
  }, true);
})();
"""

final class AppDelegate: NSObject, NSApplicationDelegate, WKNavigationDelegate, WKUIDelegate,
    WKScriptMessageHandlerWithReply, WKDownloadDelegate, UNUserNotificationCenterDelegate {
    var window: NSWindow!
    var web: WKWebView!
    var status: NSTextField!
    var service: Process?
    var origin = ""
    var quitting = false
    let defaults = UserDefaults.standard

    func applicationDidFinishLaunching(_ note: Notification) {
        buildMenu()
        let config = WKWebViewConfiguration()
        config.userContentController.addUserScript(
            WKUserScript(source: bridgeScript, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        config.userContentController.addScriptMessageHandler(self, contentWorld: .page, name: "tokencode")
        config.preferences.setValue(true, forKey: "developerExtrasEnabled")
        web = WKWebView(frame: .zero, configuration: config)
        web.navigationDelegate = self
        web.uiDelegate = self
        web.allowsMagnification = false
        web.setValue(false, forKey: "drawsBackground")

        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1240, height: 820),
                          styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
                          backing: .buffered, defer: false)
        window.title = "TokenCode"
        window.titleVisibility = .hidden
        window.titlebarAppearsTransparent = true
        window.isMovableByWindowBackground = false
        window.minSize = NSSize(width: 480, height: 420)
        window.backgroundColor = .windowBackgroundColor
        window.isReleasedWhenClosed = false
        window.contentView = web
        window.center()
        window.setFrameAutosaveName("main")

        status = NSTextField(wrappingLabelWithString: "")
        status.alignment = .center
        status.textColor = .secondaryLabelColor
        status.translatesAutoresizingMaskIntoConstraints = false
        web.addSubview(status)
        NSLayoutConstraint.activate([
            status.centerXAnchor.constraint(equalTo: web.centerXAnchor),
            status.centerYAnchor.constraint(equalTo: web.centerYAnchor),
            status.widthAnchor.constraint(lessThanOrEqualToConstant: 520),
        ])
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        UNUserNotificationCenter.current().delegate = self
        startService()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        window.makeKeyAndOrderFront(nil)
        return true
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationWillTerminate(_ note: Notification) {
        quitting = true
        service?.terminate()
    }

    // MARK: the local service

    func loginPath() -> String {
        let shell = ProcessInfo.processInfo.environment["SHELL"] ?? "/bin/zsh"
        let probe = Process()
        probe.executableURL = URL(fileURLWithPath: shell)
        probe.arguments = ["-lic", "printf '\\n__PATH__%s\\n' \"$PATH\""]
        let out = Pipe()
        probe.standardOutput = out
        probe.standardError = FileHandle.nullDevice
        probe.standardInput = FileHandle.nullDevice
        let fallback = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        do { try probe.run() } catch { return fallback }
        let deadline = DispatchTime.now() + .seconds(4)
        let done = DispatchSemaphore(value: 0)
        var text = ""
        DispatchQueue.global().async {
            text = String(data: out.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            done.signal()
        }
        if done.wait(timeout: deadline) == .timedOut { probe.terminate(); return fallback }
        for line in text.split(separator: "\n") where line.hasPrefix("__PATH__") {
            let path = String(line.dropFirst(8))
            if !path.isEmpty { return path }
        }
        return fallback
    }

    func freePort() -> Int {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        defer { close(fd) }
        var addr = sockaddr_in()
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_addr.s_addr = inet_addr("127.0.0.1")
        addr.sin_port = 0
        var len = socklen_t(MemoryLayout<sockaddr_in>.size)
        let bound = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(fd, $0, len) }
        }
        guard bound == 0 else { return 8765 }
        _ = withUnsafeMutablePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getsockname(fd, $0, &len) }
        }
        return Int(UInt16(bigEndian: addr.sin_port))
    }

    func startService() {
        status.stringValue = text("Starting…", "正在启动…")
        status.isHidden = false
        DispatchQueue.global().async {
            let path = self.loginPath()
            let port = self.freePort()
            let exe = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/tokencode-cli")
            let process = Process()
            process.executableURL = exe
            process.arguments = ["web", "--port", String(port), "--no-open", "--json"]
            var env = ProcessInfo.processInfo.environment
            env["PATH"] = path
            process.environment = env
            let home = FileManager.default.homeDirectoryForCurrentUser
            let saved = self.defaults.string(forKey: "folder").map { URL(fileURLWithPath: $0) }
            var isDir: ObjCBool = false
            let cwd = saved.flatMap { FileManager.default.fileExists(atPath: $0.path, isDirectory: &isDir) && isDir.boolValue ? $0 : nil }
            process.currentDirectoryURL = cwd ?? home
            let out = Pipe()
            process.standardOutput = out
            process.standardError = out
            process.standardInput = FileHandle.nullDevice
            var tail = ""
            var found = false
            out.fileHandleForReading.readabilityHandler = { handle in
                let chunk = String(data: handle.availableData, encoding: .utf8) ?? ""
                if chunk.isEmpty { return }
                if found { return }
                tail += chunk
                for line in tail.split(separator: "\n") {
                    guard let data = line.data(using: .utf8),
                          let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                          let url = json["url"] as? String, let target = URL(string: url) else { continue }
                    found = true
                    DispatchQueue.main.async { self.open(target) }
                    return
                }
            }
            process.terminationHandler = { _ in
                out.fileHandleForReading.readabilityHandler = nil
                DispatchQueue.main.async {
                    if self.quitting || self.service !== process { return }
                    self.service = nil
                    self.status.stringValue = self.text("The service stopped.", "服务已停止。") + "\n\n"
                        + String(tail.suffix(600)) + "\n\n" + self.text("Use TokenCode › Restart Service.", "可在菜单 TokenCode › 重启服务 中重新启动。")
                    self.status.isHidden = false
                }
            }
            do {
                try process.run()
                DispatchQueue.main.async { self.service = process }
            } catch {
                DispatchQueue.main.async { self.status.stringValue = error.localizedDescription }
            }
        }
    }

    func open(_ url: URL) {
        origin = "\(url.scheme ?? "http")://\(url.host ?? "127.0.0.1"):\(url.port ?? 80)"
        web.load(URLRequest(url: url))
    }

    @objc func restartService(_ sender: Any?) {
        let old = service
        service = nil
        old?.terminate()
        startService()
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) { status.isHidden = true }

    // MARK: links, new windows, files

    func local(_ url: URL?) -> Bool {
        guard let url = url else { return false }
        if url.scheme == "about" || url.scheme == "blob" || url.scheme == "data" { return true }
        return !origin.isEmpty && url.absoluteString.hasPrefix(origin)
    }

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
        if action.shouldPerformDownload { decisionHandler(.download); return }
        if action.targetFrame?.isMainFrame == false || local(action.request.url) { decisionHandler(.allow); return }
        if let url = action.request.url { NSWorkspace.shared.open(url) }
        decisionHandler(.cancel)
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
                 decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void) {
        let http = response.response as? HTTPURLResponse
        let attachment = (http?.value(forHTTPHeaderField: "Content-Disposition") ?? "").lowercased().hasPrefix("attachment")
        decisionHandler(attachment || !response.canShowMIMEType ? .download : .allow)
    }

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for action: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        if let url = action.request.url { NSWorkspace.shared.open(url) }
        return nil
    }

    func webView(_ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping ([URL]?) -> Void) {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = parameters.allowsMultipleSelection
        panel.canChooseDirectories = parameters.allowsDirectories
        panel.beginSheetModal(for: window) { completionHandler($0 == .OK ? panel.urls : nil) }
    }

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping () -> Void) {
        let alert = NSAlert()
        alert.messageText = message
        alert.beginSheetModal(for: window) { _ in completionHandler() }
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void) {
        let alert = NSAlert()
        alert.messageText = message
        alert.addButton(withTitle: text("OK", "好"))
        alert.addButton(withTitle: text("Cancel", "取消"))
        alert.beginSheetModal(for: window) { completionHandler($0 == .alertFirstButtonReturn) }
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        download.delegate = self
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        download.delegate = self
    }

    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse, suggestedFilename: String,
                  completionHandler: @escaping (URL?) -> Void) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = suggestedFilename
        panel.beginSheetModal(for: window) { completionHandler($0 == .OK ? panel.url : nil) }
    }

    // MARK: what the page asks for

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage,
                               replyHandler: @escaping (Any?, String?) -> Void) {
        guard message.frameInfo.isMainFrame, local(message.frameInfo.request.url),
              let body = message.body as? [String: Any], let name = body["name"] as? String else {
            replyHandler(nil, nil); return
        }
        let value = body["value"]
        switch name {
        case "pickFolder":
            let panel = NSOpenPanel()
            panel.canChooseDirectories = true
            panel.canChooseFiles = false
            panel.canCreateDirectories = true
            panel.prompt = text("Choose", "选择")
            panel.beginSheetModal(for: window) { replyHandler($0 == .OK ? panel.url?.path : nil, nil) }
        case "saveAs":
            let panel = NSSavePanel()
            panel.nameFieldStringValue = value as? String ?? ""
            panel.beginSheetModal(for: window) { replyHandler($0 == .OK ? panel.url?.path : nil, nil) }
        case "lastFolder":
            replyHandler(defaults.string(forKey: "folder"), nil)
        case "rememberFolder":
            if let folder = value as? String { defaults.set(folder, forKey: "folder") } else { defaults.removeObject(forKey: "folder") }
            replyHandler(nil, nil)
        case "attention":
            if !NSApp.isActive { NSApp.requestUserAttention(.informationalRequest) }
            replyHandler(nil, nil)
        case "focus":
            window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
            replyHandler(nil, nil)
        case "notify":
            notify(value as? [String: Any] ?? [:])
            replyHandler(nil, nil)
        case "drag":
            if let event = NSApp.currentEvent, event.type == .leftMouseDown { window.performDrag(with: event) }
            replyHandler(nil, nil)
        case "zoom":
            window.zoom(nil)
            replyHandler(nil, nil)
        default:
            replyHandler(nil, nil)
        }
    }

    func notify(_ note: [String: Any]) {
        if NSApp.isActive && window.isKeyWindow { return }
        let center = UNUserNotificationCenter.current()
        center.requestAuthorization(options: [.alert, .sound]) { granted, _ in
            guard granted else { return }
            let content = UNMutableNotificationContent()
            content.title = note["title"] as? String ?? "TokenCode"
            content.body = note["body"] as? String ?? ""
            content.sound = .default
            content.userInfo = ["session": note["id"] as? String ?? ""]
            center.add(UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil))
        }
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                withCompletionHandler done: @escaping () -> Void) {
        let session = response.notification.request.content.userInfo["session"] as? String ?? ""
        DispatchQueue.main.async {
            self.window.makeKeyAndOrderFront(nil)
            NSApp.activate(ignoringOtherApps: true)
            if !session.isEmpty { self.command("session", session) }
            done()
        }
    }

    // MARK: the menu

    func text(_ en: String, _ zh: String) -> String {
        (Locale.preferredLanguages.first ?? "en").hasPrefix("zh") ? zh : en
    }

    func command(_ name: String, _ value: String? = nil) {
        guard let data = try? JSONSerialization.data(withJSONObject: [name, value as Any? ?? NSNull()]),
              let args = String(data: data, encoding: .utf8) else { return }
        window.makeKeyAndOrderFront(nil)
        web.evaluateJavaScript("window.__tokencodeCommand && window.__tokencodeCommand(...\(args))", completionHandler: nil)
    }

    @objc func menuCommand(_ sender: NSMenuItem) {
        if let name = sender.representedObject as? String { command(name) }
    }

    @objc func openFolder(_ sender: Any?) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.beginSheetModal(for: window) { if $0 == .OK, let path = panel.url?.path { self.command("folder", path) } }
    }

    @objc func reloadPage(_ sender: Any?) { web.reload() }

    func item(_ title: String, _ key: String, _ name: String, _ mask: NSEvent.ModifierFlags = [.command]) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: #selector(menuCommand(_:)), keyEquivalent: key)
        item.keyEquivalentModifierMask = mask
        item.representedObject = name
        item.target = self
        return item
    }

    func buildMenu() {
        let main = NSMenu()
        func add(_ title: String, _ items: [NSMenuItem]) {
            let top = NSMenuItem()
            let menu = NSMenu(title: title)
            for i in items { menu.addItem(i) }
            top.submenu = menu
            main.addItem(top)
            if title == text("Window", "窗口") { NSApp.windowsMenu = menu }
        }
        let restart = NSMenuItem(title: text("Restart Service", "重启服务"), action: #selector(restartService(_:)), keyEquivalent: "")
        restart.target = self
        add("TokenCode", [
            NSMenuItem(title: text("About TokenCode", "关于 TokenCode"), action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), keyEquivalent: ""),
            .separator(),
            item(text("Settings…", "设置…"), ",", "settings"),
            restart,
            .separator(),
            NSMenuItem(title: text("Hide TokenCode", "隐藏 TokenCode"), action: #selector(NSApplication.hide(_:)), keyEquivalent: "h"),
            NSMenuItem(title: text("Quit TokenCode", "退出 TokenCode"), action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q"),
        ])
        let folder = NSMenuItem(title: text("Open Folder…", "打开文件夹…"), action: #selector(openFolder(_:)), keyEquivalent: "o")
        folder.target = self
        add(text("File", "文件"), [
            item(text("New Session", "新建会话"), "n", "new"),
            folder,
            .separator(),
            NSMenuItem(title: text("Close Window", "关闭窗口"), action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w"),
        ])
        add(text("Edit", "编辑"), [
            NSMenuItem(title: text("Undo", "撤销"), action: Selector(("undo:")), keyEquivalent: "z"),
            NSMenuItem(title: text("Redo", "重做"), action: Selector(("redo:")), keyEquivalent: "Z"),
            .separator(),
            NSMenuItem(title: text("Cut", "剪切"), action: #selector(NSText.cut(_:)), keyEquivalent: "x"),
            NSMenuItem(title: text("Copy", "拷贝"), action: #selector(NSText.copy(_:)), keyEquivalent: "c"),
            NSMenuItem(title: text("Paste", "粘贴"), action: #selector(NSText.paste(_:)), keyEquivalent: "v"),
            NSMenuItem(title: text("Select All", "全选"), action: #selector(NSText.selectAll(_:)), keyEquivalent: "a"),
            .separator(),
            item(text("Find in Session…", "在会话中查找…"), "f", "findtext"),
            item(text("Find Next", "查找下一个"), "g", "findnext"),
            item(text("Find Previous", "查找上一个"), "g", "findprev", [.command, .shift]),
        ])
        let reload = NSMenuItem(title: text("Reload", "重新载入"), action: #selector(reloadPage(_:)), keyEquivalent: "r")
        reload.target = self
        let full = NSMenuItem(title: text("Enter Full Screen", "进入全屏幕"), action: #selector(NSWindow.toggleFullScreen(_:)), keyEquivalent: "f")
        full.keyEquivalentModifierMask = [.command, .control]
        add(text("View", "显示"), [
            item(text("Search and Commands…", "搜索与命令…"), "k", "find"),
            item(text("Toggle Sidebar", "显示或隐藏侧栏"), "b", "sidebar"),
            .separator(),
            reload,
            full,
        ])
        add(text("Window", "窗口"), [
            NSMenuItem(title: text("Minimize", "最小化"), action: #selector(NSWindow.performMiniaturize(_:)), keyEquivalent: "m"),
            NSMenuItem(title: text("Zoom", "缩放"), action: #selector(NSWindow.performZoom(_:)), keyEquivalent: ""),
        ])
        NSApp.mainMenu = main
    }
}

let app = NSApplication.shared
let delegate = AppDelegate()
app.delegate = delegate
app.setActivationPolicy(.regular)
app.run()
