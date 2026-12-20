import SwiftUI

public enum KeepsPhotoQuality: String, Sendable {
    case preview = "预览"
    case highResolutionPreview = "高清预览"
    case fullSize = "全尺寸"
}

public final class KeepsPhotoFrame: Sendable {
    public let image: CGImage
    public let quality: KeepsPhotoQuality

    public init(image: CGImage, quality: KeepsPhotoQuality) {
        self.image = image
        self.quality = quality
    }

    func canReplace(_ current: KeepsPhotoFrame?) -> Bool {
        guard let current else { return true }
        if quality != current.quality { return current.quality == .preview || quality == .fullSize }
        return max(image.width, image.height) >= max(current.image.width, current.image.height)
    }
}

@MainActor @Observable
public final class KeepsPhotoViewport {
    public var visibleRect = CGRect.infinite
    public var scale: CGFloat = 1

    public init() {}
}

public struct KeepsPhotoBadge: View {
    private let quality: KeepsPhotoQuality

    public init(_ quality: KeepsPhotoQuality) {
        self.quality = quality
    }

    public var body: some View {
        Text(quality.rawValue)
            .font(.system(size: 11, weight: .medium))
            .foregroundStyle(.white)
            .padding(.horizontal, 7).padding(.vertical, 3)
            .background(.black.opacity(0.58), in: Capsule())
            .fixedSize()
            .padding(8)
            .allowsHitTesting(false)
    }
}
