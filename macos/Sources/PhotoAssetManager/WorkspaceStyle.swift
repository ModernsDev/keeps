import SwiftUI

// Neutral surfaces keep the surrounding interface from competing with the photos.
enum WorkspaceStyle {
    static let canvas = Color(nsColor: canvasColor)
    static let canvasColor = NSColor(white: 0.085, alpha: 1)
    static let panel = Color(nsColor: panelColor)
    static let panelColor = NSColor(white: 0.135, alpha: 1)
    static let field = Color.white.opacity(0.07)
    static let tile = Color(white: 0.12)
    static let selection = Color(nsColor: selectionColor)
    static let selectionColor = NSColor(white: 1, alpha: 0.12)
    static let separator = Color.white.opacity(0.08)
    static let text = Color(white: 0.9)
    static let accent = Color(red: 0.40, green: 0.68, blue: 1.0)
}

struct WorkspaceSeparator: View {
    var vertical = false
    var body: some View {
        WorkspaceStyle.separator.frame(width: vertical ? 1 : nil, height: vertical ? nil : 1)
    }
}

struct WorkspaceIconButtonStyle: ButtonStyle {
    var selected = false

    func makeBody(configuration: Configuration) -> some View { Content(configuration: configuration, selected: selected) }

    private struct Content: View {
        let configuration: ButtonStyleConfiguration
        let selected: Bool
        @Environment(\.isEnabled) private var isEnabled
        @State private var hovering = false

        var body: some View {
            configuration.label
                .font(.system(size: 14)).frame(width: 30, height: 28)
                .foregroundStyle(selected ? WorkspaceStyle.accent : WorkspaceStyle.text.opacity(0.8))
                .background(Color.white.opacity(configuration.isPressed ? 0.16 : selected || (hovering && isEnabled) ? 0.09 : 0),
                            in: RoundedRectangle(cornerRadius: 6))
                .contentShape(Rectangle())
                .opacity(isEnabled ? 1 : 0.35)
                .onHover { hovering = $0 }
        }
    }
}

struct WorkspaceErrorView: View {
    var title: String
    var details: String
    @State private var showsDetails = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title).foregroundStyle(.secondary)
            Button("查看错误详情") { showsDetails = true }.buttonStyle(.link)
        }
        .font(.caption)
        .sheet(isPresented: $showsDetails) {
            VStack(alignment: .leading, spacing: 16) {
                Text(title).font(.headline)
                ScrollView {
                    Text(details).font(.system(size: 12, design: .monospaced))
                        .textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                }
                HStack { Spacer(); Button("关闭") { showsDetails = false }.keyboardShortcut(.cancelAction) }
            }.padding(24).frame(width: 560, height: 380)
        }
    }
}

// 系统滚动条偏好变化时 NSScrollView 会重置 scrollerStyle，需保持浮层样式。
final class OverlayScrollView: NSScrollView {
    override var scrollerStyle: NSScroller.Style {
        get { .overlay }
        set { super.scrollerStyle = .overlay }
    }
}

struct OverlayScrollerConfiguration: NSViewRepresentable {
    func makeNSView(context: Context) -> ConfigurationView { ConfigurationView() }
    func updateNSView(_ view: ConfigurationView, context: Context) { view.configure() }

    final class ConfigurationView: NSView {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            NotificationCenter.default.removeObserver(self)
            guard window != nil else { return }
            NotificationCenter.default.addObserver(self, selector: #selector(preferredStyleChanged),
                name: NSScroller.preferredScrollerStyleDidChangeNotification, object: nil)
            configure()
        }

        @objc private func preferredStyleChanged() {
            DispatchQueue.main.async { [weak self] in self?.configure() }
        }

        func configure() {
            guard let scroll = enclosingScrollView else { return }
            scroll.scrollerStyle = .overlay
            scroll.autohidesScrollers = true
        }
    }
}
