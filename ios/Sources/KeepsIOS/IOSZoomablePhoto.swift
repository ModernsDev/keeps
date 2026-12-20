import SwiftUI
import UIKit
import KeepsAPI

struct IOSZoomablePhoto: UIViewControllerRepresentable {
    let asset: KeepsAsset
    let configuration: KeepsConfiguration?
    let bottomInset: CGFloat
    var toggleControls: () -> Void
    var close: () -> Void

    func makeUIViewController(context: Context) -> PhotoZoomController {
        PhotoZoomController(asset: asset, configuration: configuration, toggleControls: toggleControls, close: close)
    }

    func updateUIViewController(_ controller: PhotoZoomController, context: Context) {
        controller.bottomInset = bottomInset
        controller.update(asset: asset, configuration: configuration)
        controller.toggleControls = toggleControls
        controller.close = close
    }
}

final class PhotoZoomController: UIViewController, UIScrollViewDelegate, UIGestureRecognizerDelegate {
    private let scroll = UIScrollView()
    private let host: UIHostingController<IOSPreviewImage>
    private var asset: KeepsAsset
    private var configuration: KeepsConfiguration?
    private var viewport = CGSize.zero
    private var previewScale: CGFloat = 1
    private let photoViewport = KeepsPhotoViewport()
    var bottomInset: CGFloat = 0 {
        didSet { if oldValue != bottomInset { viewIfLoaded?.setNeedsLayout() } }
    }
    var toggleControls: () -> Void
    var close: () -> Void

    init(asset: KeepsAsset, configuration: KeepsConfiguration?, toggleControls: @escaping () -> Void, close: @escaping () -> Void) {
        self.asset = asset
        self.configuration = configuration
        self.toggleControls = toggleControls
        self.close = close
        host = UIHostingController(rootView: IOSPreviewImage(asset: asset, configuration: configuration,
                                                         loadStandard: true, photoViewport: photoViewport))
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is unavailable") }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        scroll.delegate = self
        scroll.minimumZoomScale = 1
        scroll.maximumZoomScale = 5
        scroll.showsHorizontalScrollIndicator = false
        scroll.showsVerticalScrollIndicator = false
        scroll.contentInsetAdjustmentBehavior = .never
        view.addSubview(scroll)
        addChild(host)
        host.view.backgroundColor = .clear
        scroll.addSubview(host.view)
        host.didMove(toParent: self)
        let doubleTap = UITapGestureRecognizer(target: self, action: #selector(zoom(_:)))
        doubleTap.numberOfTapsRequired = 2
        let singleTap = UITapGestureRecognizer(target: self, action: #selector(toggle))
        singleTap.require(toFail: doubleTap)
        singleTap.delegate = self
        scroll.addGestureRecognizer(doubleTap)
        scroll.addGestureRecognizer(singleTap)
        let down = UISwipeGestureRecognizer(target: self, action: #selector(swipeDown))
        down.direction = .down
        down.delegate = self
        scroll.addGestureRecognizer(down)
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        scroll.frame = view.bounds
        if viewport != view.bounds.size {
            viewport = view.bounds.size
            scroll.setZoomScale(1, animated: false)
            host.view.frame = view.bounds
            scroll.contentSize = viewport
        }
        updatePhotoViewport()
    }

    func update(asset: KeepsAsset, configuration: KeepsConfiguration?) {
        guard self.asset != asset || self.configuration != configuration else { return }
        self.asset = asset
        self.configuration = configuration
        refreshPreview()
    }

    func viewForZooming(in scrollView: UIScrollView) -> UIView? { host.view }

    private func updatePhotoViewport() {
        var area = view.safeAreaLayoutGuide.layoutFrame
        area.size.height = max(0, area.height - bottomInset)
        photoViewport.visibleRect = host.view.convert(area, from: view)
        photoViewport.scale = scroll.zoomScale
    }

    func scrollViewDidScroll(_ scrollView: UIScrollView) {
        updatePhotoViewport()
    }

    func scrollViewDidZoom(_ scrollView: UIScrollView) {
        updatePhotoViewport()
        let scale = min(scrollView.maximumZoomScale, ceil(scrollView.zoomScale))
        guard scale > previewScale else { return }
        previewScale = scale
        refreshPreview()
    }

    private func refreshPreview() {
        host.rootView = IOSPreviewImage(asset: asset, configuration: configuration,
                                       loadStandard: true, previewScale: previewScale, photoViewport: photoViewport)
    }

    @objc private func toggle() { toggleControls() }
    @objc private func swipeDown() { if scroll.zoomScale <= 1.01 { close() } }
    @objc private func zoom(_ gesture: UITapGestureRecognizer) {
        if scroll.zoomScale > 1.01 {
            scroll.setZoomScale(1, animated: true)
        } else {
            let point = gesture.location(in: host.view)
            let size = CGSize(width: scroll.bounds.width / 2.5, height: scroll.bounds.height / 2.5)
            scroll.zoom(to: CGRect(x: point.x - size.width / 2, y: point.y - size.height / 2,
                                   width: size.width, height: size.height), animated: true)
        }
    }

    func gestureRecognizer(_ gestureRecognizer: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
        // 预览加载失败时，保留 SwiftUI 重试按钮的点击。
        !(touch.view is UIControl)
    }
}
