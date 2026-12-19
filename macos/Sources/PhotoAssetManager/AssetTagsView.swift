import SwiftUI
import KeepsAPI

struct AssetTagsView: View {
    let asset: KeepsAsset
    @EnvironmentObject private var library: LibraryStore
    @EnvironmentObject private var batch: AIEditingBatchStore
    private var ai: AIEditingSettingsStore { batch.editor }
    @State private var draft = ""
    @State private var vocabulary: [String] = []
    @State private var libraryError: String?
    @State private var isLoadingLibrary = false

    private var blocked: Bool { library.isMutating || library.isSelectingAll || library.isOperationBlocking }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("标签").font(.headline)
            if !asset.tags.isEmpty {
                TagFlowLayout(spacing: 6) {
                    ForEach(asset.tags, id: \.self) { tag in
                        HStack(spacing: 5) {
                            Text(tag).lineLimit(1)
                            Button { remove(tag) } label: { Image(systemName: "xmark").font(.system(size: 8, weight: .bold)) }
                                .buttonStyle(.plain).foregroundStyle(.secondary)
                                .help("从所选照片移除标签“\(tag)”")
                                .accessibilityLabel("移除标签“\(tag)”")
                                .disabled(blocked)
                        }
                        .font(.system(size: 11)).padding(.horizontal, 9).padding(.vertical, 4)
                        .background(WorkspaceStyle.field, in: Capsule())
                    }
                }
            }
            HStack {
                TextField("新标签，逗号分隔", text: $draft)
                    .onSubmit { addDraft() }
                Button("添加") { addDraft() }
                    .disabled(blocked || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            HStack {
                Menu("从标签库添加（\(vocabulary.count)）") {
                    ForEach(vocabulary, id: \.self) { tag in
                        Button(tag) { append([tag]) }
                    }
                }
                .disabled(blocked || vocabulary.isEmpty)
                Button("自动生成", systemImage: "sparkles") { generate() }
                    .fixedSize()
                    .disabled(blocked || ai.isBusy)
                    .help("用设置中的 AI 账户分析所选照片，逐张追加标签并保存到标签库")
                    .accessibilityLabel("自动生成标签")
            }
            if isLoadingLibrary { ProgressView("加载标签库…").controlSize(.small) }
            if let libraryError {
                Text(libraryError).font(.caption).foregroundStyle(.red).textSelection(.enabled)
                Button("重新加载标签库") { Task { await loadVocabulary() } }
            }
        }
        .task(id: library.configuration) {
            vocabulary = []
            draft = ""
            await loadVocabulary()
        }
        .onChange(of: asset.id) { _, _ in draft = "" }
        .onChange(of: library.isMutating) { _, mutating in
            if !mutating {
                Task { await loadVocabulary() }
            }
        }
    }

    private func loadVocabulary() async {
        guard let client = library.client else { return }
        let configuration = library.configuration
        isLoadingLibrary = true
        libraryError = nil
        defer { if library.configuration == configuration { isLoadingLibrary = false } }
        do {
            let tags = try await client.tagLibrary()
            guard library.configuration == configuration, !Task.isCancelled else { return }
            vocabulary = tags
        } catch {
            guard library.configuration == configuration, !Task.isCancelled else { return }
            libraryError = LibraryStore.describe(error)
        }
    }

    private func addDraft() {
        guard !blocked else { return }
        let tags = draft.components(separatedBy: CharacterSet(charactersIn: ",，\n"))
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
        guard !tags.isEmpty else { return }
        append(tags)
        draft = ""
    }

    private func append(_ tags: [String]) {
        let library = library, configuration = library.configuration
        library.tagSelected(title: "正在添加标签…") { client, id in
            let current = try await client.asset(id: id)
            guard await library.configuration == configuration else { throw CancellationError() }
            return try await client.updateAsset(id: id, patch: KeepsAssetPatch(tags: PhotoTagSuggestions.merging(current.tags, tags)))
        }
    }

    private func remove(_ tag: String) {
        let library = library, configuration = library.configuration
        library.tagSelected(title: "正在移除标签…") { client, id in
            let current = try await client.asset(id: id)
            guard await library.configuration == configuration else { throw CancellationError() }
            return try await client.updateAsset(id: id, patch: KeepsAssetPatch(tags: current.tags.filter { $0 != tag }))
        }
    }

    private func generate() {
        let library = library, ai = ai
        let configuration = library.configuration
        library.tagSelected(title: "正在自动生成标签…") { client, id in
            guard await library.configuration == configuration else { throw CancellationError() }
            let image = FileManager.default.temporaryDirectory.appendingPathComponent("keeps-tags-\(UUID().uuidString).jpg")
            defer { try? FileManager.default.removeItem(at: image) }
            try await client.downloadCurrentStandard(assetID: id, to: image)
            let vocabulary = try await client.tagLibrary()
            guard await library.configuration == configuration else { throw CancellationError() }
            let tags = try await ai.generateTags(image: image, vocabulary: vocabulary)
            guard await library.configuration == configuration else { throw CancellationError() }
            let current = try await client.asset(id: id)
            guard await library.configuration == configuration else { throw CancellationError() }
            return try await client.updateAsset(id: id, patch: KeepsAssetPatch(tags: PhotoTagSuggestions.merging(current.tags, tags)))
        }
    }
}

private struct TagFlowLayout: Layout {
    let spacing: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let width = proposal.width ?? .infinity
        let frames = frames(width: width, subviews: subviews)
        return CGSize(width: proposal.width ?? (frames.map(\.maxX).max() ?? 0), height: frames.map(\.maxY).max() ?? 0)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        for (subview, frame) in zip(subviews, frames(width: bounds.width, subviews: subviews)) {
            subview.place(at: CGPoint(x: bounds.minX + frame.minX, y: bounds.minY + frame.minY), proposal: ProposedViewSize(frame.size))
        }
    }

    private func frames(width: CGFloat, subviews: Subviews) -> [CGRect] {
        var origin = CGPoint.zero
        var rowHeight: CGFloat = 0
        return subviews.map { subview in
            var size = subview.sizeThatFits(.unspecified)
            size.width = min(size.width, width)
            if origin.x > 0, origin.x + size.width > width {
                origin = CGPoint(x: 0, y: origin.y + rowHeight + spacing)
                rowHeight = 0
            }
            let frame = CGRect(origin: origin, size: size)
            origin.x += size.width + spacing
            rowHeight = max(rowHeight, size.height)
            return frame
        }
    }
}
