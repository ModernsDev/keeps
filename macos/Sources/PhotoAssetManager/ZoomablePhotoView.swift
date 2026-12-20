import AppKit
import KeepsAPI
import SwiftUI

struct ZoomablePhotoView: View {
    let asset: KeepsAsset
    let configuration: KeepsConfiguration?
    @State private var photo: KeepsPhotoFrame?
    @State private var exposurePreview: CGImage?
    @State private var error: String?
    @State private var retry = 0
    @EnvironmentObject private var geometryTasks: GeometryTaskStore
    @State private var exposureSession: PhotoCropSession?
    @State private var exposureProxy: URL?
    @State private var exposureEV = 0.0
    @State private var editingExposure = false
    @State private var needsOriginal = false

    private var displayedPhoto: KeepsPhotoFrame? {
        guard editingExposure else { return photo }
        guard let image = exposurePreview ?? photo?.image else { return nil }
        return KeepsPhotoFrame(image: image, quality: .preview)
    }

    var body: some View {
        ZStack {
            if let displayedPhoto {
                PhotoCanvas(photo: displayedPhoto,
                    fullLongEdge: asset.standard.map { CGFloat(max($0.width, $0.height)) },
                    needsOriginal: { if !editingExposure { needsOriginal = true } })
            } else {
                KeepsPreviewImage(asset: asset, configuration: configuration, showsQuality: true)
                    .aspectRatio(JustifiedAssetGridLayout.aspectRatio(asset.gridPreview), contentMode: .fit)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .overlay(alignment: .topTrailing) {
            if !asset.isVideo, asset.standard != nil, !editingExposure {
                Button { editingExposure = true } label: { Image(systemName: "plusminus.circle") }
                    .help("调整曝光").accessibilityLabel("调整曝光")
                    .disabled(asset.trashed || geometryTasks.isPending(assetID: asset.id))
                    .padding(8)
            }
        }
        .safeAreaInset(edge: .bottom) {
            if editingExposure {
                HStack(spacing: 12) {
                    Image(systemName: "plusminus.circle").accessibilityLabel("曝光")
                    Slider(value: $exposureEV, in: -2...2).frame(minWidth: 80, maxWidth: 240)
                        .disabled(exposureProxy == nil)
                    Text(String(format: "%+.2f EV", exposureEV)).monospacedDigit().frame(width: 80)
                    if exposureSession == nil, error == nil { ProgressView().controlSize(.small) }
                    Spacer(minLength: 8)
                    Button("取消") { editingExposure = false }
                    Button("应用") {
                        guard let exposureSession else { return }
                        do {
                            try geometryTasks.exposure(session: exposureSession, ev: exposureEV)
                            editingExposure = false
                        } catch { self.error = error.localizedDescription + "\n" + String(reflecting: error) }
                    }.disabled(exposureSession == nil || geometryTasks.isPending(assetID: asset.id))
                }.padding(12).background(WorkspaceStyle.panel)
            }
        }
        .overlay(alignment: .top) {
            if let error {
                VStack {
                    Button("重新载入清晰图像") { retry += 1 }
                    Text(error).font(.caption2).lineLimit(3).textSelection(.enabled)
                }.padding(8).background(.regularMaterial).padding(.top, 44)
            }
        }
        .help("双击切换适应窗口与 1:1；滚轮缩放；按住鼠标左键拖动")
        .task(id: "\(retry)|\(editingExposure)|\(needsOriginal)") {
            guard let configuration, !asset.isVideo, !editingExposure else { return }
            error = nil
            guard photo == nil || (needsOriginal && photo?.quality != .fullSize) else { return }
            do {
                let loaded: KeepsPhotoFrame
                if needsOriginal {
                    let source = try await SmartProxyCache.shared.standard(asset: asset, configuration: configuration)
                    let full = try await CullingFullSizeCache.shared.decode(url: source, maxPixelSize: nil)
                    loaded = KeepsPhotoFrame(image: full, quality: .fullSize)
                } else {
                    let proxy = try await SmartProxyCache.shared.display(asset: asset, configuration: configuration)
                    loaded = KeepsPhotoFrame(image: proxy, quality: .highResolutionPreview)
                }
                try Task.checkCancellation()
                photo = loaded
            } catch {
                guard !Task.isCancelled else { return }
                self.error = String(reflecting: error)
            }
        }
        .task(id: "\(editingExposure)|\(retry)") {
            exposurePreview = nil
            exposureEV = 0
            exposureSession = nil
            exposureProxy = nil
            guard editingExposure, let configuration else { return }
            error = nil
            do {
                let session = try await geometryTasks.prepareExposure(assetID: asset.id)
                let proxy = try await SmartProxyCache.shared.proxy(source: session.sourceURL,
                    identity: session.sourceID, configuration: configuration)
                try Task.checkCancellation()
                exposureProxy = proxy
                exposureSession = session
            } catch {
                guard !Task.isCancelled else { return }
                self.error = error.localizedDescription + "\n" + String(reflecting: error)
            }
        }
        .task(id: "\(exposureProxy?.path ?? "")|\(exposureEV)") {
            guard editingExposure, let exposureProxy else { return }
            do {
                try await Task.sleep(for: .milliseconds(40))
                let preview = try await SmartProxyCache.shared.render(proxy: exposureProxy, exposureEV: exposureEV)
                try Task.checkCancellation()
                exposurePreview = preview
            } catch {
                guard !Task.isCancelled else { return }
                self.error = String(reflecting: error)
            }
        }
    }
}

private struct PhotoCanvas: NSViewRepresentable {
    let photo: KeepsPhotoFrame
    let fullLongEdge: CGFloat?
    let needsOriginal: () -> Void
    func makeNSView(context: Context) -> PhotoCanvasView {
        PhotoCanvasView(image: photo.image, fullLongEdge: fullLongEdge, quality: photo.quality)
    }
    func updateNSView(_ view: PhotoCanvasView, context: Context) {
        view.needsOriginal = needsOriginal
        view.update(image: photo.image, quality: photo.quality, preserveViewport: true)
    }
}

final class PhotoCanvasView: NSView {
    private var image: CGImage
    private(set) var quality: KeepsPhotoQuality?
    private var badge: NSImage?
    private let fullLongEdge: CGFloat?
    var needsOriginal: (() -> Void)?
    // 服务端宽高是应用方向标记前的编码尺寸，只有长边可靠；比例必须取自已转正的图像。
    private var imageSize: CGSize {
        let width = CGFloat(image.width), height = CGFloat(image.height)
        let scale = fullLongEdge.map { $0 / max(width, height) } ?? 1
        return CGSize(width: width * scale, height: height * scale)
    }
    private(set) var zoom: CGFloat = 1
    private(set) var offset = CGPoint.zero
    private var fitsWindow = true
    override var isFlipped: Bool { true }

    init(image: CGImage, fullLongEdge: CGFloat? = nil, quality: KeepsPhotoQuality? = nil) {
        self.image = image
        self.quality = quality
        self.fullLongEdge = fullLongEdge
        super.init(frame: .zero)
        updateBadge()
    }
    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    var fitZoom: CGFloat {
        min(bounds.width / imageSize.width, bounds.height / imageSize.height)
    }
    var pixelZoom: CGFloat { 1 / (window?.backingScaleFactor ?? 1) }
    var imageRect: CGRect {
        let size = CGSize(width: imageSize.width * zoom, height: imageSize.height * zoom)
        return CGRect(x: (bounds.width - size.width) / 2 + offset.x,
                      y: (bounds.height - size.height) / 2 + offset.y,
                      width: size.width, height: size.height)
    }

    func update(image: CGImage, quality: KeepsPhotoQuality? = nil, preserveViewport: Bool = false) {
        guard self.image !== image || self.quality != quality else { return }
        self.image = image
        if self.quality != quality {
            self.quality = quality
            updateBadge()
        }
        if !preserveViewport { fitsWindow = true }
        resizeImage()
    }
    override func layout() { super.layout(); resizeImage() }
    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateBadge()
        resizeImage()
    }

    private func updateBadge() {
        setAccessibilityValue(quality?.rawValue)
        badge = quality.flatMap {
            let renderer = ImageRenderer(content: KeepsPhotoBadge($0))
            renderer.scale = window?.backingScaleFactor ?? 2
            return renderer.nsImage
        }
    }

    private func resizeImage() {
        if fitsWindow { zoom = fitZoom; offset = .zero }
        constrainOffset()
        needsDisplay = true
    }
    private func constrainOffset() {
        let x = max(0, (imageSize.width * zoom - bounds.width) / 2)
        let y = max(0, (imageSize.height * zoom - bounds.height) / 2)
        offset.x = min(x, max(-x, offset.x))
        offset.y = min(y, max(-y, offset.y))
    }

    override func draw(_ dirtyRect: NSRect) {
        WorkspaceStyle.canvasColor.setFill()
        bounds.fill()
        NSImage(cgImage: image, size: CGSize(width: image.width, height: image.height))
            .draw(in: imageRect, from: .zero, operation: .copy, fraction: 1,
                  respectFlipped: true, hints: [.interpolation: NSImageInterpolation.high])
        if let badge {
            let visible = imageRect.intersection(bounds)
            let rect = CGRect(x: visible.minX, y: visible.maxY - badge.size.height,
                              width: badge.size.width, height: badge.size.height)
            badge.draw(in: rect, from: .zero, operation: .sourceOver, fraction: 1, respectFlipped: true, hints: nil)
        }
    }

    func setZoom(_ requested: CGFloat, around point: CGPoint) {
        guard zoom > 0, fitZoom > 0 else { return }
        let next = min(max(fitZoom, pixelZoom * 8), max(min(fitZoom, pixelZoom), requested))
        let ratio = next / zoom
        let relative = CGPoint(x: point.x - bounds.midX, y: point.y - bounds.midY)
        offset = CGPoint(x: relative.x - (relative.x - offset.x) * ratio,
                         y: relative.y - (relative.y - offset.y) * ratio)
        zoom = next
        if next > fitZoom || next == pixelZoom { needsOriginal?() }
        fitsWindow = abs(zoom - fitZoom) < 0.000001
        constrainOffset()
        needsDisplay = true
    }

    override func mouseDown(with event: NSEvent) {
        guard event.clickCount == 2 else { return }
        if fitsWindow {
            setZoom(pixelZoom, around: convert(event.locationInWindow, from: nil))
        } else {
            fitsWindow = true
            resizeImage()
        }
    }
    override func mouseDragged(with event: NSEvent) {
        offset.x += event.deltaX
        offset.y += event.deltaY
        constrainOffset()
        needsDisplay = true
    }
    override func scrollWheel(with event: NSEvent) {
        let sensitivity: CGFloat = event.hasPreciseScrollingDeltas ? 0.01 : 0.12
        setZoom(zoom * exp(-event.scrollingDeltaY * sensitivity),
                around: convert(event.locationInWindow, from: nil))
    }
    override func magnify(with event: NSEvent) {
        setZoom(zoom * (1 + event.magnification), around: convert(event.locationInWindow, from: nil))
    }
}
