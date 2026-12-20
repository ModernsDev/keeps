import SwiftUI
import KeepsAPI

struct GallerySelectionActions {
    let selectAll: () -> Void
    let deselectAll: () -> Void
}

struct AIWorkspaceActions {
    let open: () -> Void
}

private struct AIWorkspaceKey: FocusedValueKey {
    typealias Value = AIWorkspaceActions
}

private struct GallerySelectionKey: FocusedValueKey {
    typealias Value = GallerySelectionActions
}

extension FocusedValues {
    var aiWorkspace: AIWorkspaceActions? {
        get { self[AIWorkspaceKey.self] }
        set { self[AIWorkspaceKey.self] = newValue }
    }

    var gallerySelection: GallerySelectionActions? {
        get { self[GallerySelectionKey.self] }
        set { self[GallerySelectionKey.self] = newValue }
    }
}

struct ContentView: View {
    @Environment(\.openWindow) private var openWindow
    @EnvironmentObject private var videoPlayback: VideoPlaybackStore
    @EnvironmentObject private var library: LibraryStore
    @EnvironmentObject private var batch: AIEditingBatchStore
    @EnvironmentObject private var geometryTasks: GeometryTaskStore
    @State private var showsAIWorkspace = false
    @State private var startsAIWorkspace = false
    @State private var showsImport = false
    @State private var showsDuplicateLocations = false
    @State private var showsCulling = false
    @EnvironmentObject private var importTasks: ImportTaskOwner
    private var importStore: ImportStore? { importTasks.store }
    @State private var importWindowID = UUID()
    @FocusState private var galleryFocused: Bool

    @State private var showsSidebar = true
    @State private var restoreDropHighlighted = false
    @State private var showsInspector = false
    @State private var showsFilters = false
    @State private var thumbnailSize = 190.0
    @State private var detailMode = false
    @State private var galleryReturnAssetID: UUID?
    @State private var galleryTopRow: Int?
    @State private var assetToCrop: KeepsAsset?

    var body: some View {
        Group {
            if showsAIWorkspace {
                AIEditingWorkspaceView(autoStart: startsAIWorkspace, returnToLibrary: { showsAIWorkspace = false })
                    .disabled(library.isCullingActive)
            } else if showsCulling {
                AICullingView(returnToLibrary: { showsCulling = false })
            } else {
                libraryScreen
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            AIEditingBackgroundStatus(store: batch) { showsAIWorkspace = true }
                .disabled(library.batchTagProgress != nil)
        }
        .onChange(of: library.selectedIDs) { _, _ in assetToCrop = nil }
        .onChange(of: library.configuration) { _, _ in assetToCrop = nil }
        .onChange(of: library.configuration, initial: true) { _, _ in configureGeometryTasks() }
        .onChange(of: library.isOperationBlocking) { _, _ in configureGeometryTasks() }
        .onChange(of: geometryTasks.completionRevision) { _, _ in library.refresh(force: true) }
        .task(id: proxyWindowIdentity) {
            guard detailMode, !showsAIWorkspace, !showsCulling, let configuration = library.configuration,
                  let selected = library.selectedAsset else { return }
            await SmartProxyCache.shared.prefetch(
                assets: SmartProxyCache.window(assets: library.assets, selected: selected.id),
                configuration: configuration)
        }
        .focusedSceneValue(\.aiWorkspace, AIWorkspaceActions(open: openAIWorkspace))
        .sheet(isPresented: $library.showsRejectedTrash) {
            RejectedTrashSheet(library: library)
        }
    }

    private var proxyWindowIdentity: String {
        guard detailMode, let selected = library.selectedAsset else { return "" }
        return SmartProxyCache.key([
            String(describing: library.configuration), String(showsAIWorkspace), String(showsCulling),
            SmartProxyCache.window(assets: library.assets, selected: selected.id)
                .map { "\($0.id)|\($0.standard?.version ?? "")|\($0.negativeContentHash ?? "")" }.joined(separator: ";")
        ])
    }

    private var libraryScreen: some View {
        VStack(spacing: 0) {
            topBar
            WorkspaceSeparator()
            if let client = library.client {
                NASTasksView(client: client, library: library).id(ObjectIdentifier(client))
            }
            HStack(spacing: 0) {
                HSplitView {
                    if showsSidebar {
                        sidebar
                            .frame(minWidth: 200, idealWidth: 268, maxWidth: 480)
                            .background(SidebarLayoutAutosave())
                    }
                    workspace.frame(minWidth: 360, maxWidth: .infinity, maxHeight: .infinity)
                }
                .id(showsSidebar)
                if showsInspector {
                    WorkspaceSeparator(vertical: true)
                    inspector.frame(width: 292)
                }
            }
        }
        .ignoresSafeArea(.container, edges: .top)
        .background(WorkspaceStyle.canvas)
        .foregroundStyle(WorkspaceStyle.text)
        .preferredColorScheme(.dark)
        .tint(WorkspaceStyle.accent)
        .disabled(library.isOperationBlocking)
        .overlay { if library.isOperationBlocking { Color.clear.contentShape(Rectangle()).onTapGesture {} } }
        .sheet(isPresented: $showsDuplicateLocations) {
            if let client = library.client {
                DuplicateLocationsSheet(client: client) {
                    library.refreshNavigation()
                    library.refresh(force: true)
                }
            }
        }
        .sheet(isPresented: $showsImport, onDismiss: { library.refreshNavigation(); library.refresh(force: true) }) {
            if let importStore {
                ImportView(store: importStore, initialTarget: library.query.directory)
                    .disabled(library.isOperationBlocking)
                    .onAppear { library.openImportWindows.insert(importWindowID) }
                    .onDisappear { library.openImportWindows.remove(importWindowID) }
            }
        }
        .overlay {
            if let progress = library.batchTagProgress {
                ProgressView(value: Double(progress.completed), total: Double(progress.total)) {
                    Text(progress.title)
                } currentValueLabel: {
                    Text("已完成 \(progress.completed) / \(progress.total) 张").monospacedDigit()
                }
                .frame(width: 260)
                .padding(28)
                .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 12))
            } else if library.isAISettingsBusy {
                VStack(spacing: 16) {
                    ProgressView()
                    Text("AI 修图设置正在运行，请在设置中查看进度。")
                    Button("取消", action: batch.editor.cancel)
                }.padding(28).background(.regularMaterial, in: RoundedRectangle(cornerRadius: 12))
            } else if library.isMovingDirectory {
                DirectoryMoveProgressView(library: library)
            } else if library.photoMove != nil {
                PhotoMoveProgressView(library: library)
            }
        }
        .sheet(item: $library.directoryToCreate) { directory in
            DirectoryCreateSheet(library: library, directory: directory)
                .disabled(library.isAIEditingBlocking || library.isAISettingsBusy)
        }
        .sheet(item: $library.directoryToRename) { directory in
            DirectoryRenameSheet(library: library, directory: directory)
                .disabled(library.isAIEditingBlocking || library.isAISettingsBusy)
        }
        .sheet(item: $library.directoryToTrash) { directory in
            DirectoryTrashSheet(library: library, directory: directory)
                .disabled(library.isAIEditingBlocking || library.isAISettingsBusy)
        }
        .onChange(of: library.isDirectoryOperationBlocking) { _, blocking in
            if !blocking { batch.restore(library: library) }
        }
        .task { batch.restore(library: library); library.refresh(); library.refreshNavigation(force: false) }
        .onChange(of: library.query) { _, _ in
            galleryTopRow = nil
            library.refresh()
        }
        .onChange(of: library.query.directory) { _, _ in
            assetToCrop = nil
            detailMode = false
            galleryReturnAssetID = nil
        }
    }

    private var topBar: some View {
        HStack(spacing: 4) {
            iconButton("显示或隐藏目录", icon: "sidebar.left", selected: showsSidebar) { showsSidebar.toggle() }
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                locationLabel.lineLimit(1).truncationMode(.head).help(library.locationTitle)
                if library.configuration != nil, library.lastError == nil, library.hasLoadedResults {
                    Text("\(library.total.formatted()) 张").font(.system(size: 12)).monospacedDigit()
                        .foregroundStyle(.secondary).fixedSize()
                }
            }.padding(.leading, 10)
            Spacer(minLength: 16)
            HStack(spacing: 7) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                TextField("搜索文件名、相机或标签", text: $library.query.q)
                    .textFieldStyle(.plain)
                if !library.query.q.isEmpty {
                    Button { library.query.q = "" } label: { Image(systemName: "xmark.circle.fill") }
                        .buttonStyle(.plain).foregroundStyle(.secondary).help("清除搜索")
                }
            }
            .font(.system(size: 12)).padding(.horizontal, 9).frame(height: 28)
            .background(WorkspaceStyle.field, in: RoundedRectangle(cornerRadius: 7))
            .frame(minWidth: 180, idealWidth: 260, maxWidth: 260)
            iconButton("显示或隐藏筛选", icon: "line.3.horizontal.decrease", selected: showsFilters) { showsFilters.toggle() }
            topBarSeparator
            iconButton("导入", icon: "square.and.arrow.down") {
                guard let client = library.client else { return }
                importTasks.configure(client) { library.refreshNavigation(); library.refresh(force: true) }
                importTasks.prepareNewIfCompleted()
                showsImport = true
            }
            .keyboardShortcut("i", modifiers: [.command, .shift])
            .disabled(library.client == nil)
            iconButton("重复照片", icon: "rectangle.on.rectangle") { showsDuplicateLocations = true }
                .disabled(library.client == nil)
            iconButton("刷新资料库", icon: "arrow.clockwise") { library.refresh(force: true); library.refreshNavigation() }
                .disabled(library.client == nil)
            SettingsLink { Image(systemName: "gearshape") }
                .buttonStyle(WorkspaceIconButtonStyle()).help("设置").accessibilityLabel("设置")
            topBarSeparator
            iconButton(aiEditingTitle, icon: "wand.and.stars") { openAIWorkspace() }
                .disabled(!canStartAIEditing)
                .accessibilityIdentifier("ai-editing-selected-photos")
            iconButton("AI 筛片", icon: "photo.on.rectangle.angled") { showsCulling = true }
                .disabled(!canStartAICulling)
                .help(aiCullingHelp)
                .accessibilityIdentifier("ai-culling-directory")
            iconButton("照片信息", icon: "info.circle", selected: showsInspector) { showsInspector.toggle() }
        }
        .padding(.leading, 84).padding(.trailing, 12).frame(height: 44).background(WorkspaceStyle.panel)
    }

    private var topBarSeparator: some View {
        WorkspaceSeparator(vertical: true).frame(height: 16).padding(.horizontal, 6)
    }

    private var locationLabel: Text {
        let title = library.locationTitle
        let name = Text(title.components(separatedBy: " / ").last ?? title).font(.system(size: 14, weight: .semibold))
        let parents = title.components(separatedBy: " / ").dropFirst().dropLast()
        guard !parents.isEmpty else { return name }
        let prefix = Text(parents.joined(separator: " / ") + " / ").font(.system(size: 14)).foregroundStyle(.secondary)
        return Text("\(prefix)\(name)")
    }

    private var sidebar: some View {
        VStack(alignment: .leading, spacing: 0) {
            sidebarHeader("资料库")
            RestorePhotosDropTarget(library: library, highlighted: $restoreDropHighlighted) {
                scopeButton("全部照片", count: library.counts?.all, trashed: false, picked: false)
                    .overlay {
                        if restoreDropHighlighted {
                            RoundedRectangle(cornerRadius: 6).strokeBorder(WorkspaceStyle.accent, lineWidth: 2)
                                .padding(.horizontal, 8).allowsHitTesting(false)
                        }
                    }
            }.frame(height: 30)
            scopeButton("精选", count: library.counts?.picked, trashed: false, picked: true)
            scopeButton("回收站", count: library.counts?.trashed, trashed: true, picked: false)
                .contextMenu {
                    Button("清空 Keeps 回收站…", role: .destructive) { library.openRejectedTrash(emptyingTrash: true) }
                        .disabled(library.isOperationBlocking || library.isMutating || !library.isStartupReady)
                }
            sidebarHeader("目录").padding(.top, 18)
            if library.isLoadingNavigation && !library.isRefreshingDirectoryAfterTrash {
                ProgressView().progressViewStyle(.linear)
                    .accessibilityLabel("正在读取目录")
                    .padding(.horizontal, 16).padding(.bottom, 8)
            }
            DirectoryOutlineView(library: library).padding(.leading, 8)
            if let error = library.navigationError {
                WorkspaceErrorView(title: "目录暂时不可用", details: error).padding(12)
                Button("重试读取目录") { library.refreshNavigation() }.padding(.horizontal, 12)
            }

        }.padding(.top, 12).background(WorkspaceStyle.panel)
    }

    private var workspace: some View {
        VStack(spacing: 0) {
            if showsFilters { filters; WorkspaceSeparator() }
            galleryContent.frame(maxWidth: .infinity, maxHeight: .infinity)
            if let error = library.lastError, !library.assets.isEmpty {
                WorkspaceErrorView(title: "请求失败", details: error)
                    .frame(maxWidth: .infinity, alignment: .leading).padding(10)
            }
            GeometryTaskStatusView(store: geometryTasks, configuration: library.configuration)
            if assetToCrop == nil { bottomBar }
        }
    }

    @ViewBuilder private var galleryContent: some View {
        if library.configuration == nil {
            ContentUnavailableView {
                Label("连接 Keeps Server", systemImage: "server.rack")
            } description: { Text("在应用设置中连接 Keeps Server，浏览和整理照片。") }
            actions: { SettingsLink { Text("打开设置") } }
        } else if let error = library.lastError, library.assets.isEmpty {
            ContentUnavailableView {
                Label("无法加载资料库", systemImage: "network.slash")
            } description: { WorkspaceErrorView(title: "请检查服务器连接后重试。", details: error) }
            actions: { Button("重试") { library.refresh(force: true) } }
        } else if !library.hasLoadedResults && library.isLoading {
            ProgressView("正在读取目录内容…").frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if library.assets.isEmpty {
            ContentUnavailableView("没有符合条件的照片", systemImage: "photo.on.rectangle", description: Text("可调整筛选条件，或在“设置 → 来源”中添加服务器目录并扫描。"))
        } else {
            gallery
        }
    }

    private var gallery: some View {
        ZStack {
            if detailMode, let asset = assetToCrop {
                PhotoCropEditor(asset: asset) { assetToCrop = nil; galleryFocused = true }
                    .id(asset.id)
            } else if detailMode, let asset = library.selectedAsset {
                ZoomablePhotoView(asset: asset, configuration: library.configuration)
                    .onChange(of: library.isLoading, initial: true) { _, loading in
                        guard !loading, library.lastError == nil, library.nextCursor != nil,
                              library.assets.suffix(KeepsPhotoPrefetch.after).contains(where: { $0.id == asset.id }) else { return }
                        library.loadMore()
                    }
                    .id("\(asset.id)|\(asset.standard?.version ?? "")|\(asset.negativeContentHash ?? "")|\(String(describing: library.configuration))")
                    .padding(24)
                    .overlay {
                        if asset.isVideo {
                            Button { playVideo(asset) } label: {
                                Label("播放影片", systemImage: "play.circle.fill").font(.title2).padding(12)
                            }.buttonStyle(.borderedProminent)
                        }
                    }
                    .overlay(alignment: .topLeading) {
                        if asset.flagState == "rejected" {
                            Label("已弃用", systemImage: "xmark.circle.fill")
                                .font(.system(size: 14, weight: .semibold))
                                .foregroundStyle(WorkspaceStyle.text)
                                .padding(.horizontal, 12).padding(.vertical, 8)
                                .background(WorkspaceStyle.panel, in: RoundedRectangle(cornerRadius: 6))
                                .padding(24)
                                .allowsHitTesting(false)
                        }
                    }
            } else {
                GeometryReader { geometry in
                    let rows = galleryRows(width: max(1, geometry.size.width - 2))
                    ScrollViewReader { proxy in
                        ScrollView {
                            LazyVStack(alignment: .leading, spacing: JustifiedAssetGridLayout.spacing) {
                                ForEach(rows, id: \.indices.lowerBound) { row in
                                    VStack(alignment: .leading, spacing: JustifiedAssetGridLayout.spacing) {
                                        if let day = row.day {
                                            Text(day).font(.headline).accessibilityAddTraits(.isHeader)
                                                .padding(.horizontal, 10).padding(.vertical, 8)
                                        }
                                        HStack(spacing: JustifiedAssetGridLayout.spacing) {
                                            ForEach(library.assets[row.indices]) { asset in
                                                galleryTile(asset, height: row.height)
                                            }
                                        }
                                    }
                                    .id(row.indices.lowerBound)
                                }
                                if library.nextCursor != nil {
                                    ProgressView()
                                        .opacity(library.isLoading && !library.isCheckingRevision ? 1 : 0)
                                        .frame(maxWidth: .infinity)
                                        .padding()
                                        .onAppear { library.setPaginationVisible(true) }
                                        .onDisappear { library.setPaginationVisible(false) }
                                }
                            }.scrollTargetLayout()
                                .padding(1)
                                .background(OverlayScrollerConfiguration())
                        }
                        .scrollPosition(id: $galleryTopRow, anchor: .top)
                        .onChange(of: library.assets.map(\.id)) { oldIDs, newIDs in
                            guard let top = galleryTopRow,
                                  let index = JustifiedAssetGridLayout.retainedAnchorIndex(
                                    oldIDs: oldIDs, newIDs: newIDs, topIndex: top),
                                  let row = rows.first(where: { $0.indices.contains(index) }) else { return }
                            galleryTopRow = row.indices.lowerBound
                        }
                        .onAppear {
                            guard let assetID = galleryReturnAssetID,
                                  let index = library.assets.firstIndex(where: { $0.id == assetID }),
                                  let row = rows.first(where: { $0.indices.contains(index) }) else { return }
                            proxy.scrollTo(row.indices.lowerBound, anchor: .center)
                            galleryReturnAssetID = nil
                        }
                    }
                }
            }
        }
        .focusable(assetToCrop == nil)
        .focusEffectDisabled()
        .focused($galleryFocused)
        .focusedValue(\.gallerySelection, GallerySelectionActions(
            selectAll: { library.selectAll() }, deselectAll: { library.deselectAll() }
        ))
        .onKeyPress(keys: [.leftArrow]) { key in
            guard assetToCrop == nil else { return .ignored }
            library.selectAdjacent(-1, extending: key.modifiers.contains(.shift)); return .handled
        }
        .onKeyPress(keys: [.rightArrow]) { key in
            guard assetToCrop == nil else { return .ignored }
            library.selectAdjacent(1, extending: key.modifiers.contains(.shift)); return .handled
        }
        .onKeyPress(keys: ["a"]) { key in
            guard assetToCrop == nil else { return .ignored }
            guard key.modifiers.contains(.command) || key.modifiers.contains(.control) else { return .ignored }
            library.selectAll(); return .handled
        }
        .onKeyPress(.escape) {
            if assetToCrop != nil {
                assetToCrop = nil
            } else if detailMode {
                returnToGallery()
            } else {
                library.deselectAll()
            }
            return .handled
        }
    }

    private func galleryRows(width: CGFloat) -> [(indices: Range<Int>, height: CGFloat, day: String?)] {
        let ratios = library.assets.map { JustifiedAssetGridLayout.aspectRatio($0.gridPreview) }
        let groups: [(range: Range<Int>, title: String?)] = library.query.trashed
            ? KeepsTrashDay.groups(library.assets.map(\.trashedAt)).map { ($0.range, $0.title) }
            : [(ratios.indices, nil)]
        return groups.flatMap { group in
            JustifiedAssetGridLayout.rows(aspectRatios: Array(ratios[group.range]), availableWidth: width, targetHeight: thumbnailSize * 0.78)
                .map { row in
                    let start = group.range.lowerBound
                    return ((row.indices.lowerBound + start)..<(row.indices.upperBound + start), row.height,
                            row.indices.lowerBound == 0 ? group.title : nil)
                }
        }
    }

    private func returnToGallery() {
        guard detailMode else { return }
        assetToCrop = nil
        galleryReturnAssetID = library.selectedAsset?.id
        detailMode = false
        galleryFocused = true
    }

    private func galleryTile(_ asset: KeepsAsset, height: CGFloat) -> some View {
        RemotePreview(asset: asset)
            .frame(width: height * JustifiedAssetGridLayout.aspectRatio(asset.gridPreview), height: height)
            .background(WorkspaceStyle.tile)
            .overlay(alignment: .bottomLeading) {
                if asset.rating > 0 || asset.flagState != "unflagged" {
                    HStack(spacing: 5) {
                        if asset.flagState == "picked" { Image(systemName: "flag.fill") }
                        if asset.flagState == "rejected" { Image(systemName: "xmark") }
                        if asset.rating > 0 { Text(String(repeating: "★", count: max(0, min(asset.rating, 5)))) }
                    }.font(.system(size: 10)).foregroundStyle(.white)
                        .padding(.horizontal, 7).padding(.vertical, 3)
                        .background(.black.opacity(0.6), in: Capsule()).padding(6)
                }
            }
            .overlay {
                if library.selectedIDs.contains(asset.id) {
                    Rectangle().strokeBorder(.black.opacity(0.5), lineWidth: 4)
                    Rectangle().strokeBorder(WorkspaceStyle.accent, lineWidth: 3)
                }
            }
            .contentShape(Rectangle())
            .overlay {
                PhotoDragSource(item: { library.photoDragItem(for: asset.id) }, open: {
                    library.select(asset.id, extending: false)
                    if asset.isVideo { playVideo(asset) } else { detailMode = true }
                    galleryFocused = true
                }) { modifiers in
                    galleryFocused = true
                    library.select(asset.id, extending: modifiers.contains(.command) || modifiers.contains(.control),
                                   range: modifiers.contains(.shift))
                }
            }
            .help(asset.originalFilename)
            .contextMenu {
                if asset.isVideo { Button("播放影片") { playVideo(asset) } }
                if asset.trashed {
                    Button("从回收站恢复", systemImage: "arrow.uturn.backward") { library.restorePhotos([asset.id]) }
                        .disabled(library.isMutating || library.isSelectingAll)
                }
                rotationActions(for: asset)
                Divider()
                Button("选择此照片") { library.select(asset.id, extending: false) }
                Button("全选当前目录照片") { library.selectAll() }
                Button("取消选择") { library.deselectAll() }
            }
            .accessibilityLabel(asset.originalFilename)
            .accessibilityAddTraits(.isButton)
            .accessibilityAction { library.select(asset.id) }
            .accessibilityAddTraits(library.selectedIDs.contains(asset.id) ? [.isSelected] : [])
    }

    private func playVideo(_ asset: KeepsAsset) {
        guard let client = library.client else { return }
        videoPlayback.open(asset: asset, client: client)
        openWindow(id: "video-player")
    }

    private func configureGeometryTasks() {
        geometryTasks.configure(library.isOperationBlocking ? nil : library.configuration)
    }

    @ViewBuilder private func rotationActions(for asset: KeepsAsset) -> some View {
        Button("向左旋转 90°") { geometryTasks.rotate(assetID: asset.id, quarterTurns: -1) }
            .disabled(adjustmentUnavailable(for: asset))
        Button("向右旋转 90°") { geometryTasks.rotate(assetID: asset.id, quarterTurns: 1) }
            .disabled(adjustmentUnavailable(for: asset))
        Button("旋转 180°") { geometryTasks.rotate(assetID: asset.id, quarterTurns: 2) }
            .disabled(adjustmentUnavailable(for: asset))
    }

    private func adjustmentUnavailable(for asset: KeepsAsset) -> Bool {
        asset.trashed || library.isOperationBlocking || geometryTasks.isPending(assetID: asset.id) || geometryTasks.storageError != nil || library.configuration == nil
    }

    private var bottomBar: some View {
        HStack(spacing: 14) {
            HStack(spacing: 2) {
                iconButton("网格视图", icon: "square.grid.2x2", selected: !detailMode) { returnToGallery() }
                iconButton("单张视图", icon: "rectangle", selected: detailMode) {
                if library.selectedAsset == nil, let first = library.assets.first { library.select(first.id, extending: false) }
                detailMode = true
                galleryFocused = true
            }.disabled(library.assets.isEmpty)
            }
            if detailMode, let asset = library.selectedAsset {
                WorkspaceSeparator(vertical: true).frame(height: 16)
                Button { assetToCrop = asset; galleryFocused = false } label: { Image(systemName: "crop") }
                    .buttonStyle(.plain).help("裁剪").accessibilityLabel("裁剪")
                    .disabled(adjustmentUnavailable(for: asset) || asset.standard == nil)
                Button { geometryTasks.rotate(assetID: asset.id, quarterTurns: -1) } label: { Image(systemName: "rotate.left") }
                    .buttonStyle(.plain).help("向左旋转 90°").accessibilityLabel("向左旋转 90°")
                    .disabled(adjustmentUnavailable(for: asset))
                Button { geometryTasks.rotate(assetID: asset.id, quarterTurns: 1) } label: { Image(systemName: "rotate.right") }
                    .buttonStyle(.plain).help("向右旋转 90°").accessibilityLabel("向右旋转 90°")
                    .disabled(adjustmentUnavailable(for: asset))
                Button("180°") { geometryTasks.rotate(assetID: asset.id, quarterTurns: 2) }
                    .buttonStyle(.plain).help("旋转 180°").accessibilityLabel("旋转 180°")
                    .disabled(adjustmentUnavailable(for: asset))
            }
            if !library.selectedIDs.isEmpty {
                WorkspaceSeparator(vertical: true).frame(height: 16)
                if library.query.trashed {
                    Button("恢复所选照片", systemImage: "arrow.uturn.backward") { library.restorePhotos(library.selectedIDs) }
                        .disabled(library.isMutating || library.isSelectingAll)
                }
                HStack(spacing: 6) {
                    ForEach(1...5, id: \.self) { rating in
                        Button { library.updateSelected(KeepsAssetPatch(rating: library.selectedAsset?.rating == rating ? 0 : rating)) } label: {
                            Image(systemName: "star.fill").foregroundStyle(rating <= (library.selectedAsset?.rating ?? 0) ? WorkspaceStyle.text : Color(white: 0.36))
                        }.buttonStyle(.plain).help("\(rating) 星")
                    }
                    WorkspaceSeparator(vertical: true).frame(height: 16).padding(.horizontal, 6)
                    Button { library.updateSelected(KeepsAssetPatch(flagState: library.selectedAsset?.flagState == "picked" ? "unflagged" : "picked")) } label: {
                        Image(systemName: "flag.fill").foregroundStyle(library.selectedAsset?.flagState == "picked" ? WorkspaceStyle.text : Color(white: 0.36))
                    }.buttonStyle(.plain).help("留用")
                    Button { library.updateSelected(KeepsAssetPatch(flagState: library.selectedAsset?.flagState == "rejected" ? "unflagged" : "rejected")) } label: {
                        Image(systemName: "flag.slash.fill")
                            .foregroundStyle(library.selectedAsset?.flagState == "rejected" ? WorkspaceStyle.text : Color(white: 0.36))
                            .padding(.horizontal, 8).padding(.vertical, 5)
                            .background(library.selectedAsset?.flagState == "rejected" ? WorkspaceStyle.field : Color.clear, in: RoundedRectangle(cornerRadius: 4))
                    }.buttonStyle(.plain)
                        .help(library.selectedAsset?.flagState == "rejected" ? "取消弃用" : "标记为弃用")
                        .accessibilityLabel(library.selectedAsset?.flagState == "rejected" ? "取消弃用" : "标记为弃用")
                        .accessibilityAddTraits(library.selectedAsset?.flagState == "rejected" ? [.isSelected] : [])
                    Button { library.updateSelected(KeepsAssetPatch(flagState: "unflagged")) } label: {
                        Label("无状态", systemImage: "flag")
                    }.buttonStyle(.plain).fixedSize()
                        .help("清除所选照片的标记")
                }.disabled(library.isMutating || library.isSelectingAll)
            }
            Group {
                if library.isLoading && !library.hasLoadedResults { Text("正在读取…") }
                else if library.configuration != nil && library.lastError == nil {
                    Text(selectionSummary).foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 4)
            if library.isSelectingAll { Text("正在选择全部照片…").foregroundStyle(.secondary) }
            if (library.isLoading && !library.isCheckingRevision) || library.isMutating { ProgressView().controlSize(.small) }
            if !detailMode && !showsInspector {
                Image(systemName: "photo").font(.system(size: 9)).foregroundStyle(.secondary)
                Slider(value: $thumbnailSize, in: 130...300).controlSize(.mini).frame(width: 110).help("缩略图大小")
                    .accessibilityLabel("缩略图大小")
                Image(systemName: "photo").font(.system(size: 13)).foregroundStyle(.secondary)
            }
        }.font(.system(size: 11)).monospacedDigit().padding(.horizontal, 12).frame(height: 38).background(WorkspaceStyle.panel)
            .overlay(alignment: .top) { WorkspaceSeparator() }
    }

    private var selectionSummary: String {
        if detailMode, let selected = library.selectedAsset,
           library.selectedIDs.count == 1,
           let index = library.assets.firstIndex(where: { $0.id == selected.id }) {
            return "第 \((index + 1).formatted()) / \(max(library.total, library.assets.count).formatted()) 张"
        }
        return library.selectedIDs.isEmpty ? "" : "已选 \(library.selectedIDs.count.formatted()) 张"
    }

    private var inspector: some View {
        VStack(alignment: .leading, spacing: 0) {
            if let asset = library.selectedAsset { AssetDetailView(asset: asset) }
            else {
                VStack(spacing: 12) {
                    Image(systemName: "info.circle").font(.system(size: 28)).foregroundStyle(.secondary)
                    Text("选择照片以查看信息").font(.system(size: 12)).foregroundStyle(.secondary)
                }.frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }.background(WorkspaceStyle.panel)
    }

    private func openAIWorkspace() {
        startsAIWorkspace = !library.selectedIDs.isEmpty
        if startsAIWorkspace { batch.prepare(library: library) }
        showsAIWorkspace = true
    }

    private var aiEditingTitle: String {
        batch.batch != nil ? "打开调色工作台" : library.selectedIDs.count > 1 ? "AI 调色（\(library.selectedIDs.count) 张）" : "AI 调色"
    }

    private var canStartAIEditing: Bool {
        (batch.batch != nil || !library.selectedIDs.isEmpty) && library.client != nil && !library.isOperationBlocking &&
        !library.isMutating && !library.isSelectingAll && !library.isCheckingConnection && !library.isUpdatingHiddenDirectory &&
        !library.isImportingPhotos && library.directoryToCreate == nil && library.directoryToRename == nil && library.directoryToTrash == nil
    }

    private var canStartAICulling: Bool {
        library.cullingDirectory != nil && library.client != nil && !library.isMutating && !batch.isRunning && !batch.editor.isBusy
    }

    private var aiCullingHelp: String {
        library.cullingDirectory == nil ? "请选择照片或目录" : "从选中的照片开始筛选所在目录"
    }

    private func iconButton(_ title: String, icon: String, selected: Bool = false, action: @escaping () -> Void) -> some View {
        Button(action: action) { Image(systemName: icon) }
            .buttonStyle(WorkspaceIconButtonStyle(selected: selected)).help(title).accessibilityLabel(title)
    }

    private func sidebarHeader(_ title: String) -> some View {
        Text(title).font(.system(size: 11, weight: .semibold)).foregroundStyle(.secondary)
            .padding(.horizontal, 16).padding(.bottom, 6)
    }

    private var filters: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 10) { filterPickers; filterFields.frame(minWidth: 220, maxWidth: 340); Spacer(minLength: 0) }
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 10) { filterPickers; Spacer(minLength: 0) }
                filterFields
            }
        }
        .controlSize(.small).font(.system(size: 12))
        .padding(.horizontal, 12).padding(.vertical, 8).background(WorkspaceStyle.panel)
    }

    @ViewBuilder private var filterPickers: some View {
        Group {
            Picker("评分", selection: $library.query.minRating) {
                Text("全部评分").tag(0)
                ForEach(1...5, id: \.self) { Text("至少 \($0) 星").tag($0) }
            }
            if !library.query.trashed {
                Picker("排序", selection: $library.query.sort) {
                    Text("拍摄时间倒序").tag("capture_desc")
                    Text("拍摄时间正序").tag("capture_asc")
                    Text("文件名").tag("filename")
                    Text("评分倒序").tag("rating_desc")
                }
            }
        }.labelsHidden().fixedSize()
    }

    private var filterFields: some View {
        HStack(spacing: 10) {
            TextField("按标签筛选", text: Binding(get: { library.query.tag ?? "" }, set: { library.query.tag = $0.isEmpty ? nil : $0 }))
                .textFieldStyle(.plain).padding(.horizontal, 8).frame(height: 22)
                .background(WorkspaceStyle.field, in: RoundedRectangle(cornerRadius: 5))
            if library.query.directory != nil {
                Toggle("含子目录", isOn: $library.query.recursive).toggleStyle(.checkbox).fixedSize()
            }
        }
    }

    private func scopeButton(_ title: String, count: Int?, trashed: Bool, picked: Bool) -> some View {
        Button {
            library.showLibrary(trashed: trashed, picked: picked)
        } label: {
            HStack(spacing: 8) {
                Image(systemName: trashed ? "trash" : (picked ? "flag" : "photo.on.rectangle"))
                    .frame(width: 18).foregroundStyle(.secondary)
                Text(title)
                Spacer()
                if let count { Text(count.formatted()).font(.system(size: 11)).monospacedDigit().foregroundStyle(.secondary) }
            }
            .font(.system(size: 13)).padding(.horizontal, 8).frame(height: 30).contentShape(Rectangle())
            .background(library.query.directory == nil && library.query.trashed == trashed && (library.query.flagState == "picked") == picked ? WorkspaceStyle.selection : .clear, in: RoundedRectangle(cornerRadius: 6))
        }.buttonStyle(.plain).padding(.horizontal, 8)
    }
}

struct RemotePreview: View {
    var asset: KeepsAsset
    var loadStandard = false
    @EnvironmentObject private var library: LibraryStore

    var body: some View {
        KeepsPreviewImage(asset: asset, configuration: library.configuration, loadStandard: loadStandard,
                          placeholderDelay: loadStandard ? .milliseconds(150) : .zero)
    }
}

struct AssetDetailView: View {
    @EnvironmentObject private var library: LibraryStore
    @EnvironmentObject private var exposureTasks: ExposureTaskStore
    var asset: KeepsAsset
    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                RemotePreview(asset: asset)
                    .aspectRatio(JustifiedAssetGridLayout.aspectRatio(asset.gridPreview), contentMode: .fit)
                    .clipShape(RoundedRectangle(cornerRadius: 6))
                    .frame(maxWidth: .infinity, maxHeight: 220)
                VStack(alignment: .leading, spacing: 5) {
                    Text(asset.originalFilename).font(.system(size: 14, weight: .semibold)).textSelection(.enabled)
                    Group {
                        let camera = [asset.cameraMake, asset.cameraModel, asset.lensModel].filter { !$0.isEmpty }.joined(separator: " · ")
                        if !camera.isEmpty { Text(camera).textSelection(.enabled) }
                        if let captureTime = asset.captureTime {
                            Text(captureTime.prefix(16).replacingOccurrences(of: "T", with: " ")).monospacedDigit()
                        }
                        if let date = asset.deletionDate {
                            Text("删除时间：\(date.formatted(date: .abbreviated, time: .shortened))")
                        }
                    }.font(.system(size: 11)).foregroundStyle(.secondary)
                }
                if library.selectedIDs.count > 1 { Text("评分、标记及标签将应用于所选 \(library.selectedIDs.count) 张照片；底片设置仅作用于当前照片。").font(.caption).foregroundStyle(.secondary) }
                PhotoRatingControls(rating: asset.rating, flag: asset.flagState) { rating in
                    library.updateSelected(KeepsAssetPatch(rating: rating))
                } setFlag: { flag in
                    library.updateSelected(KeepsAssetPatch(flagState: flag))
                }
                AssetTagsView(asset: asset)
                WorkspaceSeparator()
                if let configuration = library.configuration {
                    KeepsAssetVersionsView(assetID: asset.id, revision: asset.updatedAt, configuration: configuration,
                        onSetNegative: { version in exposureTasks.setNegative(assetID: asset.id, contentHash: version.contentHash) },
                        negativeChangePending: asset.trashed || exposureTasks.isPending(assetID: asset.id)) { _ in
                        guard library.configuration == configuration else { return }
                        library.refresh(force: true)
                    }.id(asset.id.uuidString + configuration.baseURL.absoluteString + configuration.libraryID)
                }
                if asset.trashed { Button("从回收站恢复") { library.restorePhotos([asset.id]) } }
            }.padding(16).controlSize(.small).disabled(library.isMutating)
                .background(OverlayScrollerConfiguration())
        }
        .font(.system(size: 12))
    }
}

struct ServerSettingsView: View {
    @EnvironmentObject private var library: LibraryStore
    @State private var baseURL = ""
    @State private var libraryID = "local-library"
    @State private var credential = ""
    @State private var showsManual = false

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label("Keeps Server", systemImage: "server.rack").font(.title2)
            Form {
                KeepsAccountView(configuration: library.configuration, isBusy: library.isCheckingConnection) {
                    _ = await library.connect($0, save: true)
                }
            }
            .formStyle(.grouped).scrollContentBackground(.hidden).frame(minHeight: 220)
            DisclosureGroup("手动连接", isExpanded: $showsManual) {
            Form {
                TextField("NAS Server 地址", text: $baseURL, prompt: Text("http://192.168.0.50:2283"))
                    .accessibilityIdentifier("server-base-url")
                TextField("资料库", text: $libraryID)
                    .accessibilityIdentifier("server-library-id")
                SecureField("服务访问令牌", text: $credential)
                    .accessibilityIdentifier("server-access-credential")
            }
            .textFieldStyle(.roundedBorder)
            .disabled(library.isCheckingConnection)
            HStack {
                Spacer()
                Button("测试连接") { check(save: false) }
                Button("验证并保存") { check(save: true) }
            }.disabled(library.isCheckingConnection || baseURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || libraryID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            if let message = library.connectionMessage {
                Label(message, systemImage: "checkmark.circle.fill").foregroundStyle(.green)
                    .font(.callout).accessibilityIdentifier("server-connection-success")
            }
            if let error = library.connectionError {
                Text(error).font(.caption).foregroundStyle(.red).textSelection(.enabled)
                    .accessibilityIdentifier("server-connection-error")
            }
            if library.isCheckingConnection {
                HStack { ProgressView().controlSize(.small); Text("正在验证服务连接…").font(.caption) }
            }
        }
        .padding(24).frame(width: 540)
        .onAppear {
            baseURL = library.configuration?.baseURL.absoluteString ?? "http://192.168.0.50:2283"
            libraryID = library.configuration?.libraryID ?? "local-library"
            credential = library.configuration?.accessCredential ?? ""
            library.clearConnectionFeedback()
        }
        .onChange(of: baseURL) { _, _ in library.clearConnectionFeedback() }
        .onChange(of: libraryID) { _, _ in library.clearConnectionFeedback() }
        .onChange(of: credential) { _, _ in library.clearConnectionFeedback() }
    }

    private func check(save: Bool) {
        Task { await library.checkConnection(baseURL: baseURL, libraryID: libraryID, accessCredential: credential, save: save) }
    }
}

private struct SidebarLayoutAutosave: NSViewRepresentable {
    func makeNSView(context: Context) -> PersistenceView { PersistenceView() }
    func updateNSView(_ nsView: PersistenceView, context: Context) {}

    final class PersistenceView: NSView {
        private weak var splitView: NSSplitView?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard window != nil else {
                // 隐藏侧边栏后只剩一个分栏，不应覆盖用户保存的双栏布局。
                splitView?.autosaveName = nil
                splitView = nil
                return
            }
            var ancestor = superview
            while let view = ancestor {
                if let splitView = view as? NSSplitView {
                    self.splitView = splitView
                    splitView.autosaveName = "Keeps.Library.Sidebar"
                    return
                }
                ancestor = view.superview
            }
        }
    }
}


private struct DuplicateLocationsSheet: View {
    let client: KeepsClient
    let onChange: () -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var items: [KeepsDuplicateLocation] = []
    @State private var working = true
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("重复照片的位置").font(.title2)
            Text("为每张照片选择图库归属。磁盘上的原片和 XMP 会保留在各自的位置。")
                .foregroundStyle(.secondary)
            if working { ProgressView() }
            if let error { Text(error).foregroundStyle(.red).textSelection(.enabled) }
            if items.isEmpty && !working && error == nil {
                Text("没有发现跨目录重复照片。").foregroundStyle(.secondary)
            }
            List(items) { item in
                Section(item.filename) {
                    ForEach(item.locations) { location in
                        let selected = location.paths.contains { $0 == item.selectedPath }
                        HStack(alignment: .top) {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(location.directory).font(.headline).textSelection(.enabled)
                                if !selected && location.paths.contains(where: { $0 == item.displayedPath }) {
                                    Text("当前显示目录").font(.caption).foregroundStyle(.secondary)
                                }
                                ForEach(location.paths, id: \.self) { Text($0).font(.caption).textSelection(.enabled) }
                            }
                            Spacer()
                            if selected { Text("已选位置").foregroundStyle(.secondary) }
                            else if let path = location.paths.first {
                                Button("保留此位置") { Task { await choose(item.id, path: path) } }
                                    .disabled(working)
                            }
                        }
                    }
                }
            }
            HStack {
                Button("刷新") { Task { await load() } }.disabled(working)
                Spacer()
                Button("完成") { dismiss() }.keyboardShortcut(.defaultAction).disabled(working)
            }
        }
        .padding(24).frame(minWidth: 700, minHeight: 420)
        .task { await load() }
    }

    private func load() async {
        working = true
        defer { working = false }
        do { items = try await client.duplicateLocations(); error = nil }
        catch { self.error = error.localizedDescription }
    }

    private func choose(_ id: UUID, path: String) async {
        working = true
        defer { working = false }
        do {
            try await client.choosePhotoLocation(assetID: id, path: path)
            onChange()
            items = try await client.duplicateLocations()
            error = nil
        } catch { self.error = error.localizedDescription }
    }
}
