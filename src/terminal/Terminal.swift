import AppKit
import SwiftTerm

private final class RemoteTerminal: LocalProcessTerminalView {
    override func accessibilityValue() -> Any? {
        terminalStateSnapshot().visibleRows.map(\.text).joined(separator: "\n")
    }

    override func processFailedToStart(_ source: LocalProcess, error: LocalProcessError) {
        super.processFailedToStart(source, error: error)
        (superview as? SSHPanel)?.disconnected()
    }

    override func processTerminated(_ source: LocalProcess, exitCode: Int32?) {
        super.processTerminated(source, exitCode: exitCode)
        (superview as? SSHPanel)?.disconnected()
    }
}

// Only forward terminal I/O and resizing. The remote host gets no clipboard or URL access.
private final class SSHPanel: NSView, TerminalViewDelegate {
    var command: [String] = []
    weak var previousResponder: NSResponder?
    var terminal: LocalProcessTerminalView?
    private lazy var reconnect = NSButton(title: "Reconnect", target: self, action: #selector(connect))

    @objc func connect() {
        reconnect.removeFromSuperview()
        terminal?.removeFromSuperview()
        var options = TerminalOptions(enableSixelReported: false)
        options.kittyGraphics.storageLimitBytesPerScreen = 0
        let view = RemoteTerminal(frame: bounds, font: .monospacedSystemFont(ofSize: 13, weight: .regular), options: options)
        view.autoresizingMask = [.width, .height]
        view.terminalDelegate = self
        view.resolvesLinksAgainstShellDirectory = false
        view.nativeBackgroundColor = NSColor(srgbRed: 19 / 255, green: 20 / 255, blue: 22 / 255, alpha: 1)
        view.nativeForegroundColor = .white
        view.setAccessibilityElement(true)
        view.setAccessibilityRole(.textArea)
        view.setAccessibilityLabel("Remote terminal")
        terminal = view
        addSubview(view)
        window?.makeFirstResponder(view)
        var env = Terminal.getEnvironmentVariables()
        for key in ["PATH", "SSH_AUTH_SOCK"] {
            if let value = ProcessInfo.processInfo.environment[key] { env.append("\(key)=\(value)") }
        }
        view.startProcess(executable: command[0], args: Array(command.dropFirst()), environment: env)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if window?.firstResponder === terminal, event.modifierFlags.intersection(.deviceIndependentFlagsMask) == .command {
            switch event.charactersIgnoringModifiers {
            case "c": terminal?.copy(self)
            case "v": terminal?.paste(self)
            default: return super.performKeyEquivalent(with: event)
            }
            return true
        }
        return super.performKeyEquivalent(with: event)
    }

    func disconnected() {
        reconnect.sizeToFit()
        reconnect.setFrameOrigin(NSPoint(x: bounds.width - reconnect.frame.width - 12, y: 8))
        reconnect.autoresizingMask = [.minXMargin, .maxYMargin]
        addSubview(reconnect)
    }

    func send(source: TerminalView, data: ArraySlice<UInt8>) {
        terminal?.send(source: source, data: data)
    }

    func sizeChanged(source: TerminalView, newCols: Int, newRows: Int) {
        terminal?.sizeChanged(source: source, newCols: newCols, newRows: newRows)
    }

    func setTerminalTitle(source: TerminalView, title: String) {}
    func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {}
    func scrolled(source: TerminalView, position: Double) {}
    func rangeChanged(source: TerminalView, startY: Int, endY: Int) {}
    func requestOpenLink(source: TerminalView, request: TerminalLinkRequest) {}
}

@MainActor private var panel: SSHPanel?

@MainActor @_cdecl("raster_terminal_prepare")
public func prepare(_ argv: UnsafePointer<UnsafePointer<CChar>>, _ count: Int) {
    guard panel == nil else { return }
    let shell = SSHPanel(frame: .zero)
    shell.command = UnsafeBufferPointer(start: argv, count: count).map { String(cString: $0) }
    shell.setAccessibilityElement(true)
    shell.setAccessibilityRole(.group)
    shell.appearance = NSAppearance(named: .darkAqua)
    panel = shell
}

@MainActor @_cdecl("raster_terminal_show")
public func show(_ parent: NSView, _ x: Double, _ y: Double, _ width: Double, _ height: Double) -> NSView? {
    guard let panel else { return nil }
    let frame = NSRect(x: x, y: parent.isFlipped ? y : parent.bounds.height - y - height, width: width, height: height)
    if panel.frame != frame { panel.frame = frame }
    guard panel.superview == nil else { return panel }
    panel.previousResponder = parent.window?.firstResponder
    parent.addSubview(panel)
    if let terminal = panel.terminal {
        parent.window?.makeFirstResponder(terminal)
    } else {
        panel.connect()
    }
    return panel
}

@MainActor @_cdecl("raster_terminal_hide")
public func hide(_ disconnect: Bool) {
    guard let shell = panel else { return }
    shell.window?.makeFirstResponder(shell.previousResponder)
    shell.removeFromSuperview()
    if disconnect {
        shell.terminal?.terminate()
        panel = nil
    }
}
