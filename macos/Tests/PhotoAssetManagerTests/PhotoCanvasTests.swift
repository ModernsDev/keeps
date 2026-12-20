import AppKit
import KeepsAPI
import Testing
@testable import PhotoAssetManager

@MainActor
struct PhotoCanvasTests {
    private func image(width: Int, height: Int) throws -> CGImage {
        let context = try #require(CGContext(data: nil, width: width, height: height,
            bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
        return try #require(context.makeImage())
    }

    private func canvas(width: Int = 2000, height: Int = 1000, fullLongEdge: CGFloat? = nil,
                        quality: KeepsPhotoQuality? = nil) throws -> PhotoCanvasView {
        let view = PhotoCanvasView(image: try image(width: width, height: height), fullLongEdge: fullLongEdge, quality: quality)
        view.frame = CGRect(x: 0, y: 0, width: 1000, height: 600)
        view.layout()
        return view
    }

    @Test func zoomPreservesPointUnderPointer() throws {
        let view = try canvas()
        #expect(view.zoom == 0.5)
        view.setZoom(1, around: CGPoint(x: 750, y: 300))
        #expect(view.zoom == 1)
        #expect(view.offset.x == -250)
        #expect(view.offset.y == 0)
    }

    @Test func portraitProxyKeepsItsRatioAndFullPixelScale() throws {
        let view = try canvas(width: 300, height: 400, fullLongEdge: 4000)
        #expect(view.imageRect == CGRect(x: 275, y: 0, width: 450, height: 600))
        view.setZoom(1, around: CGPoint(x: 500, y: 300))
        #expect(view.imageRect.size == CGSize(width: 3000, height: 4000))
    }

    @Test func zoomKeepsPreviewBadgeUntilTheImageIsReplaced() throws {
        let view = try canvas(width: 300, height: 400, fullLongEdge: 1600, quality: .highResolutionPreview)
        var requested = false
        view.needsOriginal = { requested = true }
        view.setZoom(view.pixelZoom, around: CGPoint(x: 530, y: 340))
        #expect(requested)
        #expect(view.quality == .highResolutionPreview)
        let rect = view.imageRect
        let full = try image(width: 1200, height: 1600)
        view.update(image: full, quality: .fullSize, preserveViewport: true)
        #expect(view.quality == .fullSize)
        #expect(view.imageRect == rect)
        view.update(image: full, quality: .preview, preserveViewport: true)
        #expect(view.quality == .preview)
    }

    @Test func zoomLimitsAndFitRecentering() throws {
        let view = try canvas()
        view.setZoom(100, around: CGPoint(x: 1000, y: 600))
        #expect(view.zoom == view.pixelZoom * 8)
        view.setZoom(0.001, around: .zero)
        #expect(view.zoom == view.fitZoom)
        #expect(view.offset == .zero)
    }
}
