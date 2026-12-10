import Combine
import Foundation
import KeepsAPI
import Testing
@testable import PhotoAssetManager

@MainActor struct ImportStoreTests {
    @Test func preparesUploadsAndFinishesActualSourceFiles() async throws {
        let fixture = try makeFixture()
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        var messages: [String] = []
        let subscription = fixture.store.$message.sink { messages.append($0) }
        defer { subscription.cancel() }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        #expect(fixture.store.completedFiles == 2)
        #expect(fixture.store.sentBytes == 6)
        #expect(fixture.store.totalBytes == 6)
        let snapshot = fixture.state.snapshot()
        #expect(sortedConcurrentUploads(snapshot.events) == ["prepare", "upload:a.nef", "upload:nested/b.heic", "finish"])
        #expect(messages.contains("全部文件已保存到 NAS，可以断开来源设备。NAS 正在查重、发布并生成缩略图…"))
        #expect(messages.last?.contains("导入完成") == true)
        #expect(snapshot.manifests.first?.targetPath == "incoming")
        #expect(snapshot.manifests.first?.deduplicate == true)
        #expect(snapshot.manifests.first?.preserveStructure == false)
        #expect(snapshot.manifests.first?.files.allSatisfy { $0.sha256 == nil } == true)
        #expect(snapshot.manifests.first?.files.map(\.relativePath) == ["a.nef", "nested/b.heic"])
        #expect(try Data(contentsOf: fixture.root.appendingPathComponent("a.nef")) == Data("abc".utf8))
        #expect(try Data(contentsOf: fixture.root.appendingPathComponent("nested/b.heic")) == Data("abc".utf8))
    }

    @Test func reportsDuplicateReturnedByFinishAfterUploadingAllFiles() async throws {
        let fixture = try makeFixture(skipFirst: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.deduplicate = true
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.skippedFiles == 1)
        #expect(fixture.store.completedFiles == 2)
        let snapshot = fixture.state.snapshot()
        #expect(sortedConcurrentUploads(snapshot.events) == ["prepare", "upload:a.nef", "upload:nested/b.heic", "finish"])
        #expect(fixture.store.duplicatePaths == ["archive/a.nef"])
        #expect(snapshot.manifests.first?.deduplicate == true)
        #expect(snapshot.manifests.first?.files.allSatisfy { $0.sha256 == nil } == true)
    }

    @Test func entirelyDuplicateBatchFinishesWithoutAnIndexJobAndAllowsNextImport() async throws {
        let fixture = try makeFixture(skipFirst: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        try FileManager.default.removeItem(at: fixture.root.appendingPathComponent("nested/b.heic"))
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.isComplete)
        #expect(fixture.store.job == nil)
        #expect(fixture.store.duplicatePaths == ["archive/a.nef"])
        fixture.store.reset()
        #expect(fixture.store.manifest == nil)
    }

    @Test func uploadsThreeFilesConcurrentlyAndFinishesOnlyAfterAllSidecars() async throws {
        let fixture = try makeFixture()
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        for name in ["a.jpg", "a.nef.xmp", "a.xmp"] {
            try Data("abc".utf8).write(to: fixture.root.appendingPathComponent(name))
        }
        var byteProgress: [Int64] = []
        let subscription = fixture.store.$sentBytes.sink { byteProgress.append($0) }
        defer { subscription.cancel() }
        fixture.state.holdUploads()
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("active:3", state: fixture.state)
        #expect(fixture.store.completedFiles == 0)
        #expect(!fixture.state.snapshot().events.contains("finish"))
        fixture.state.releaseUploads()
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        let snapshot = fixture.state.snapshot()
        #expect(snapshot.maximumUploads == 3)
        let events = snapshot.events.filter { !$0.hasPrefix("active:") }
        #expect(sortedConcurrentUploads(events) == ["prepare", "upload:a.jpg", "upload:a.nef", "upload:a.nef.xmp", "upload:a.xmp", "upload:nested/b.heic", "finish"])
        #expect(fixture.store.sentBytes == 15)
        #expect(byteProgress == byteProgress.sorted())
        #expect(fixture.store.completedFiles == 5)
    }

    @Test func resumesLegacyMatchedAndUploadedGroupWithoutReupload() async throws {
        let fixture = try makeFixture(legacyUploaded: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.completedFiles == 2)
        #expect(fixture.store.sentBytes == 6)
        #expect(fixture.state.snapshot().events == ["prepare", "upload:nested/b.heic", "finish"])
    }

    @Test func uploadFailureResumesSameManifestAndSkipsCompletedFile() async throws {
        let fixture = try makeFixture(failUpload: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.deduplicate = false
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage != nil)
        #expect(fixture.store.job == nil)
        #expect(fixture.store.completedFiles == 1)
        #expect(fixture.store.sentBytes == 3)
        let firstManifest = try #require(fixture.store.manifest)

        fixture.store.start(targetPath: "changed-target")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        #expect(fixture.store.completedFiles == 2)
        let snapshot = fixture.state.snapshot()
        #expect(snapshot.events == ["prepare", "upload:a.nef", "upload:nested/b.heic", "prepare", "upload:nested/b.heic", "finish"])
        #expect(snapshot.manifests.count == 2)
        #expect(snapshot.manifests.allSatisfy { $0.id == firstManifest.id && $0.targetPath == "incoming" })
        #expect(snapshot.manifests.allSatisfy { $0.files.map(\.id) == firstManifest.files.map(\.id) })
    }

    @Test func automaticallyResumesWhenSourceReturnsToOriginalPath() async throws {
        try await checkSourceReconnect(restoreOriginalPath: true)
    }

    @Test func automaticallyResumesWhenBookmarkResolvesToRenamedSource() async throws {
        try await checkSourceReconnect(restoreOriginalPath: false)
    }

    private func checkSourceReconnect(restoreOriginalPath: Bool) async throws {
        let renamed = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let fixture = try makeFixture(afterFirstUpload: { root in
            try FileManager.default.moveItem(at: root, to: renamed)
        })
        defer {
            fixture.store.pause()
            try? FileManager.default.removeItem(at: fixture.root)
            try? FileManager.default.removeItem(at: renamed)
        }
        var waitingMessages: [String] = []
        let subscription = fixture.store.$message.sink { message in
            guard message.contains("来源已断开") else { return }
            waitingMessages.append(message)
            #expect(fixture.store.isBusy)
            #expect(fixture.store.errorMessage == nil)
            #expect(fixture.store.completedFiles == 1)
            if restoreOriginalPath {
                do { try FileManager.default.moveItem(at: renamed, to: fixture.root) }
                catch { Issue.record(error); fixture.store.pause() }
            }
        }
        defer { subscription.cancel() }

        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store, attempts: 1_000)
        #expect(waitingMessages == ["来源已断开：\(fixture.root.path)。重新连接后自动继续同一批次，已上传的文件不会重复上传。"])
        #expect(fixture.store.isComplete)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        let expectedRoot = restoreOriginalPath ? fixture.root : renamed
        #expect(fixture.store.source?.resolvingSymlinksInPath().path == expectedRoot.resolvingSymlinksInPath().path)
        let snapshot = fixture.state.snapshot()
        #expect(snapshot.events == ["prepare", "upload:a.nef", "prepare", "upload:nested/b.heic", "finish"])
        let firstManifest = try #require(snapshot.manifests.first)
        #expect(snapshot.manifests.count == 2)
        #expect(snapshot.manifests.allSatisfy { $0.id == firstManifest.id && $0.files.map(\.id) == firstManifest.files.map(\.id) })
    }

    @Test func preservedStructureSurvivesUploadRetry() async throws {
        let fixture = try makeFixture(failUpload: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.preserveStructure = true
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage != nil)
        fixture.store.preserveStructure = false
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        let manifests = fixture.state.snapshot().manifests
        #expect(manifests.count == 2)
        #expect(manifests.allSatisfy { $0.preserveStructure })
        #expect(manifests.allSatisfy { $0.files.map(\.relativePath) == ["a.nef", "nested/b.heic"] })
    }

    @Test func changedSourcePreventsResumeFromCommittingOldUploads() async throws {
        let fixture = try makeFixture(failUpload: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.completedFiles == 1)
        let previousEvents = fixture.state.snapshot().events
        try Data("changed source".utf8).write(to: fixture.root.appendingPathComponent("nested/b.heic"))
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage?.contains("来源文件发生变化") == true)
        #expect(fixture.store.job == nil)
        #expect(fixture.state.snapshot().events == previousEvents + ["prepare"])
    }

    @Test func finishTimeoutQueriesSameBatchWithoutUploadingAgain() async throws {
        let fixture = try makeFixture(failFinish: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        #expect(fixture.store.sentBytes == 6)
        let snapshot = fixture.state.snapshot()
        #expect(sortedConcurrentUploads(snapshot.events) == ["prepare", "upload:a.nef", "upload:nested/b.heic", "finish", "status"])
        #expect(snapshot.manifests.count == 1)
    }

    @Test func publishingPollsUntilFilesAreCommitted() async throws {
        let fixture = try makeFixture(publishing: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        #expect(fixture.store.publishedFiles == 2)
        #expect(fixture.state.snapshot().events.suffix(2) == ["finish", "status"])
    }

    @Test func prepareTimeoutRetriesOriginalManifest() async throws {
        let fixture = try makeFixture(failPrepare: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        let manifests = fixture.state.snapshot().manifests
        #expect(manifests.count == 2)
        #expect(manifests.first?.id == manifests.last?.id)
    }

    @Test func failedPublicationCanResumeWithoutSourceFiles() async throws {
        let fixture = try makeFixture(failPublication: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage?.contains("publication failed") == true)
        #expect(fixture.store.job == nil)
        try FileManager.default.removeItem(at: fixture.root)
        let restored = ImportStore(client: fixture.store.client)
        #expect(restored.isFinishing)
        #expect(restored.completedFiles == restored.fileCount)
        #expect(restored.sentBytes == restored.totalBytes)
        restored.start(targetPath: "incoming")
        try await waitForCompletion(restored)
        #expect(restored.errorMessage == nil)
        #expect(restored.job?.id == "import-job")
        #expect(sortedConcurrentUploads(fixture.state.snapshot().events) == ["prepare", "upload:a.nef", "upload:nested/b.heic", "finish", "finish"])
    }

    @Test func restartRestoresBatchAndUploadedFiles() async throws {
        let fixture = try makeFixture(failUpload: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        let previous = try #require(fixture.store.manifest)
        let restored = ImportStore(client: fixture.store.client)
        #expect(restored.manifest?.id == previous.id)
        #expect(restored.fileCount == 2)
        restored.reset()
        #expect(restored.manifest?.id == previous.id)
        restored.start(targetPath: "other")
        try await waitForCompletion(restored)
        #expect(restored.job?.id == "import-job")
        #expect(fixture.state.snapshot().events.filter { $0 == "upload:a.nef" }.count == 1)
    }

    @Test func lostFinalUploadResponseResumesAfterSourceRemoval() async throws {
        let fixture = try makeFixture(failUpload: true, acceptFailedUpload: true)
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        let id = try #require(fixture.store.manifest?.id)
        #expect(fixture.store.job == nil)
        try FileManager.default.removeItem(at: fixture.root)
        let restored = ImportStore(client: fixture.store.client)
        #expect(restored.manifest?.id == id)
        restored.start(targetPath: "incoming")
        try await waitForCompletion(restored)
        #expect(restored.errorMessage == nil)
        #expect(restored.job?.id == "import-job")
        #expect(fixture.state.snapshot().events.filter { $0 == "upload:nested/b.heic" }.count == 1)
    }

    @Test(arguments: [true, false]) func cancelledOrFailedUploadWithdrawsActiveBytes(cancel: Bool) async throws {
        let persistence = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: persistence) }
        let fixture = try makeFixture(failUpload: !cancel, legacyUploaded: true, persistenceDirectory: persistence)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.state.holdUploads()
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("active:1", state: fixture.state)
        #expect(fixture.store.sentBytes == 3)
        try fixture.state.reportHeldUploadBytes(2)
        let deadline = ContinuousClock.now + .seconds(5)
        while fixture.store.sentBytes != 5, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(fixture.store.sentBytes == 5)
        if cancel { fixture.store.pause() } else { fixture.state.releaseUploads() }
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.sentBytes == 3)
        #expect(fixture.store.completedFiles == 1)
        #expect((fixture.store.errorMessage == nil) == cancel)
    }

    @Test func pauseMessageTracksFinishAcknowledgementAcrossRestart() async throws {
        let persistence = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: persistence) }
        let fixture = try makeFixture(gatedPipeline: true, persistenceDirectory: persistence)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.state.holdNextFinish()
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("pending:finish:1", state: fixture.state)
        fixture.store.pause()
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.sentBytes == fixture.store.totalBytes)
        #expect(fixture.store.message == "文件已全部保存到 NAS，点击继续导入可提交 NAS 处理")

        let resumed = ImportStore(client: fixture.store.client, persistenceDirectory: persistence)
        resumed.start(targetPath: "incoming")
        try await waitForEvent("source:1", state: fixture.state)
        resumed.pause()
        try await waitForCompletion(resumed)
        #expect(resumed.message.contains("NAS 继续后台导入"))

        let acknowledged = ImportStore(client: fixture.store.client, persistenceDirectory: persistence)
        fixture.state.holdNextFinish()
        acknowledged.start(targetPath: "incoming")
        try await waitForEvent("pending:finish:2", state: fixture.state)
        acknowledged.pause()
        try await waitForCompletion(acknowledged)
        #expect(acknowledged.message.contains("NAS 继续后台导入"))
    }

    @Test func pauseDuringUploadCancelsRequestsWithoutClaimingMedia() async throws {
        let fixture = try makeFixture(gatedPipeline: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.state.holdUploads()
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("active:2", state: fixture.state)
        #expect(fixture.store.job == nil)
        fixture.store.pause()
        try await waitForCompletion(fixture.store)
        let events = fixture.state.snapshot().events
        #expect(events.filter { $0.hasPrefix("cancel:upload:") }.count == 2)
        #expect(!events.contains("finish"))
        #expect(!events.contains("claim:first"))
        fixture.state.releaseUploads()
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("source:1", state: fixture.state)
        #expect(fixture.store.completedFiles == 2)
        #expect(fixture.state.snapshot().events.filter { $0 == "claim:first" }.count == 1)
        fixture.store.pause()
        try await waitForCompletion(fixture.store)
        #expect(fixture.state.snapshot().events.filter { $0 == "cancel:source" }.count == 1)
    }

    @Test func mediaFailureKeepsCompletedUploadsAndRetriesWithoutSource() async throws {
        let fixture = try makeFixture(gatedPipeline: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("source:1", state: fixture.state)
        fixture.state.failPendingSource()
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage != nil)
        #expect(fixture.store.completedFiles == 2)
        try FileManager.default.removeItem(at: fixture.root)
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("source:2", state: fixture.state)
        fixture.store.pause()
        try await waitForCompletion(fixture.store)
        #expect(fixture.state.snapshot().events.filter { $0.hasPrefix("upload:") }.count == 2)
    }

    @Test func twoMediaTasksRunTogetherWhileProgressPollsAndBothRestore() async throws {
        let persistence = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: persistence) }
        let fixture = try makeFixture(gatedPipeline: true, parallelMedia: true, persistenceDirectory: persistence)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("source:media-1:1", state: fixture.state)
        try await waitForEvent("source:media-2:1", state: fixture.state)
        try await waitForEvent("progress:2", state: fixture.state)
        let deadline = ContinuousClock.now + .seconds(30)
        while fixture.store.indexedFiles < 2, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(fixture.store.indexedFiles >= 2)
        #expect(!fixture.state.snapshot().events.contains("claim:media-3"))
        fixture.store.pause()
        try await waitForCompletion(fixture.store)
        let checkpoint = try #require(FileManager.default.contentsOfDirectory(at: persistence, includingPropertiesForKeys: nil).first)
        let saved = try #require(JSONSerialization.jsonObject(with: Data(contentsOf: checkpoint)) as? [String: Any])
        #expect((saved["mediaTasks"] as? [[String: Any]])?.count == 2)
        let restored = ImportStore(client: fixture.store.client, persistenceDirectory: persistence)
        restored.start(targetPath: "incoming")
        try await waitForEvent("source:media-1:2", state: fixture.state)
        try await waitForEvent("source:media-2:2", state: fixture.state)
        restored.pause()
        try await waitForCompletion(restored)
        #expect(fixture.state.snapshot().events.filter { $0.hasPrefix("claim:media-") }.count == 2)
        #expect(fixture.state.snapshot().events.filter { $0 == "cancel:source:media-1" }.count == 2)
        #expect(fixture.state.snapshot().events.filter { $0 == "cancel:source:media-2" }.count == 2)
    }

    @Test func legacySingleMediaCheckpointResumesWithoutReclaimingTask() async throws {
        let persistence = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: persistence) }
        let fixture = try makeFixture(gatedPipeline: true, persistenceDirectory: persistence)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        fixture.store.start(targetPath: "incoming")
        try await waitForEvent("source:1", state: fixture.state)
        fixture.store.pause()
        try await waitForCompletion(fixture.store)
        let checkpoint = try #require(FileManager.default.contentsOfDirectory(at: persistence, includingPropertiesForKeys: nil).first)
        var saved = try #require(JSONSerialization.jsonObject(with: Data(contentsOf: checkpoint)) as? [String: Any])
        saved["mediaTask"] = (saved.removeValue(forKey: "mediaTasks") as? [[String: Any]])?.first
        try JSONSerialization.data(withJSONObject: saved).write(to: checkpoint)
        let restored = ImportStore(client: fixture.store.client, persistenceDirectory: persistence)
        restored.start(targetPath: "incoming")
        try await waitForEvent("source:2", state: fixture.state)
        restored.pause()
        try await waitForCompletion(restored)
        #expect(fixture.state.snapshot().events.filter { $0 == "claim:first" }.count == 1)
    }

    @Test func uploadsVideoOnlyFolderAndResumesSameBatch() async throws {
        let fixture = try makeFixture(failFinish: true)
        defer { try? FileManager.default.removeItem(at: fixture.root) }
        try FileManager.default.moveItem(at: fixture.root.appendingPathComponent("a.nef"), to: fixture.root.appendingPathComponent("a.MP4"))
        try FileManager.default.moveItem(at: fixture.root.appendingPathComponent("nested/b.heic"), to: fixture.root.appendingPathComponent("nested/b.mov"))
        fixture.store.start(targetPath: "incoming")
        try await waitForCompletion(fixture.store)
        #expect(fixture.store.errorMessage == nil)
        #expect(fixture.store.job?.id == "import-job")
        let snapshot = fixture.state.snapshot()
        #expect(snapshot.manifests.first?.files.map(\.relativePath) == ["a.MP4", "nested/b.mov"])
        #expect(sortedConcurrentUploads(snapshot.events) == ["prepare", "upload:a.MP4", "upload:nested/b.mov", "finish", "status"])
    }

    private func sortedConcurrentUploads(_ events: [String]) -> [String] {
        var result: [String] = []
        var uploads: [String] = []
        for event in events {
            if event.hasPrefix("upload:") {
                uploads.append(event)
            } else {
                result += uploads.sorted() + [event]
                uploads.removeAll()
            }
        }
        return result + uploads.sorted()
    }

    private func waitForEvent(_ event: String, state: ImportScenario) async throws {
        // These gates verify ordering, not latency; leave the main actor available to drive imports.
        let deadline = ContinuousClock.now + .seconds(30)
        while !state.snapshot().events.contains(event) {
            guard ContinuousClock.now < deadline else {
                throw NSError(domain: "ImportStoreTests", code: 2, userInfo: [NSLocalizedDescriptionKey: "未收到 HTTP 闸门事件：" + event])
            }
            try await Task.sleep(for: .milliseconds(5))
        }
    }

    private func makeFixture(failUpload: Bool = false, failFinish: Bool = false, skipFirst: Bool = false, legacyUploaded: Bool = false, publishing: Bool = false, failPrepare: Bool = false, failPublication: Bool = false, acceptFailedUpload: Bool = false, gatedPipeline: Bool = false, parallelMedia: Bool = false, persistenceDirectory: URL? = nil, afterFirstUpload: (@Sendable (URL) throws -> Void)? = nil) throws -> (root: URL, store: ImportStore, state: ImportScenario) {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root.appendingPathComponent("nested"), withIntermediateDirectories: true)
        try Data("abc".utf8).write(to: root.appendingPathComponent("a.nef"))
        try Data("abc".utf8).write(to: root.appendingPathComponent("nested/b.heic"))
        let host = UUID().uuidString.lowercased() + ".invalid"
        let state = ImportScenario(failUpload: failUpload, failFinish: failFinish, skipFirst: skipFirst, legacyUploaded: legacyUploaded, publishing: publishing, failPrepare: failPrepare, failPublication: failPublication, acceptFailedUpload: acceptFailedUpload, gatedPipeline: gatedPipeline, parallelMedia: parallelMedia, gateSecond: failUpload || afterFirstUpload != nil)
        ImportProtocol.scenarios.register(state, host: host)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ImportProtocol.self]
        let client = KeepsClient(configuration: KeepsConfiguration(baseURL: URL(string: "https://\(host)")!, libraryID: "test"), session: URLSession(configuration: configuration))
        let store = ImportStore(client: client, persistenceDirectory: persistenceDirectory)
        if failUpload || afterFirstUpload != nil {
            state.firstCompletion = store.$completedFiles.filter { $0 == 1 }.prefix(1).sink { [weak state] _ in
                do { try afterFirstUpload?(root) }
                catch { Issue.record(error) }
                state?.releaseSecond(disconnected: afterFirstUpload != nil)
            }
        }
        store.selectSource(root)
        return (root, store, state)
    }

    private func waitForCompletion(_ store: ImportStore, attempts: Int = 400) async throws {
        for _ in 0..<attempts {
            if !store.isBusy { return }
            try await Task.sleep(for: .milliseconds(5))
        }
        throw NSError(domain: "ImportStoreTests", code: 1, userInfo: [NSLocalizedDescriptionKey: "导入未在测试期限内完成"])
    }
}

private final class ImportScenario: @unchecked Sendable {
    private let lock = NSLock()
    private var failUpload: Bool
    private var failPrepare: Bool
    private var failPublication: Bool
    private var failFinish: Bool
    private let acceptFailedUpload: Bool
    private let skipFirst: Bool
    private let publishing: Bool
    private let gatedPipeline: Bool
    private let parallelMedia: Bool
    private let legacyUploaded: Bool
    private var gateSecond: Bool
    private var disconnected = false
    var firstCompletion: AnyCancellable?
    private var holdingFinish = false
    private var holdingUploads = false
    private var maximumUploads = 0
    private var claimedMedia = 0
    private var progressPolls = 0
    private var pending: [String: ImportProtocol] = [:]
    private var sourceRequests = 0
    private var claimed = false
    private var manifests: [KeepsImportManifest] = []
    private var uploaded: Set<UUID> = []
    private var events: [String] = []

    init(failUpload: Bool, failFinish: Bool, skipFirst: Bool, legacyUploaded: Bool, publishing: Bool, failPrepare: Bool, failPublication: Bool, acceptFailedUpload: Bool, gatedPipeline: Bool, parallelMedia: Bool, gateSecond: Bool) {
        self.legacyUploaded = legacyUploaded
        self.gateSecond = gateSecond
        self.parallelMedia = parallelMedia
        self.gatedPipeline = gatedPipeline
        self.acceptFailedUpload = acceptFailedUpload
        self.failPrepare = failPrepare
        self.failPublication = failPublication
        self.publishing = publishing
        self.skipFirst = skipFirst
        self.failUpload = failUpload
        self.failFinish = failFinish
    }

    func snapshot() -> (events: [String], manifests: [KeepsImportManifest], maximumUploads: Int) {
        lock.lock(); defer { lock.unlock() }
        return (events, manifests, maximumUploads)
    }

    func holdNextFinish() {
        lock.lock(); defer { lock.unlock() }
        holdingFinish = true
    }

    func reportHeldUploadBytes(_ bytes: Int64) throws {
        lock.lock()
        let task = pending.first(where: { $0.key.hasPrefix("upload:") })?.value.task
        lock.unlock()
        let upload = try #require(task)
        let delegate = try #require(upload.delegate)
        delegate.urlSession?(.shared, task: upload, didSendBodyData: bytes, totalBytesSent: bytes, totalBytesExpectedToSend: 3)
    }

    func holdUploads() {
        lock.lock(); defer { lock.unlock() }
        holdingUploads = true
    }

    func releaseUploads() {
        lock.lock()
        holdingUploads = false
        let requests = pending.filter { $0.key.hasPrefix("upload:") }
        for key in requests.keys { pending.removeValue(forKey: key) }
        lock.unlock()
        for instance in requests.values { instance.reply(using: self) }
    }

    func releaseSecond(disconnected: Bool) {
        lock.lock()
        gateSecond = false
        self.disconnected = disconnected
        let instance = pending.removeValue(forKey: "second")
        lock.unlock()
        instance?.reply(using: self)
    }

    func hold(_ protocolInstance: ImportProtocol) -> Bool {
        lock.lock(); defer { lock.unlock() }
        guard let manifest = manifests.last else { return false }
        let request = protocolInstance.request
        let path = request.url!.path
        if request.httpMethod == "PUT", let file = manifest.files.first(where: { path.hasSuffix($0.id.uuidString) }) {
            if holdingUploads {
                pending["upload:" + file.relativePath] = protocolInstance
                let active = pending.count
                maximumUploads = max(maximumUploads, active)
                events.append("active:\(active)")
                return true
            }
            if gateSecond, file.relativePath == "nested/b.heic" {
                pending["second"] = protocolInstance
                return true
            }
        }
        if holdingFinish, request.httpMethod == "POST", path.hasSuffix("/finish") {
            holdingFinish = false
            pending["finish"] = protocolInstance
            events.append("pending:finish:\(1 + events.filter { $0.hasPrefix("pending:finish:") }.count)")
            return true
        }
        guard gatedPipeline else { return false }
        if parallelMedia, path.hasSuffix("/source") {
            let id = request.url!.deletingLastPathComponent().lastPathComponent
            let event = "source:" + id
            events.append(event)
            events.append(event + ":\(events.filter { $0 == event }.count)")
            pending[event] = protocolInstance
            return true
        }
        if path.hasSuffix("/tasks/first/source") {
            sourceRequests += 1
            events.append("source:\(sourceRequests)")
            pending["source"] = protocolInstance
            return true
        }
        return false
    }

    func stopped(_ protocolInstance: ImportProtocol) {
        lock.lock(); defer { lock.unlock() }
        if let key = pending.first(where: { $0.value === protocolInstance })?.key {
            pending.removeValue(forKey: key)
            events.append("cancel:" + key)
        }
    }

    func failPendingSource() {
        lock.lock()
        let source = pending.removeValue(forKey: "source")
        lock.unlock()
        if let source { source.client?.urlProtocol(source, didFailWithError: URLError(.badServerResponse)) }
    }

    func respond(to request: URLRequest) throws -> Data {
        lock.lock(); defer { lock.unlock() }
        let path = request.url!.path
        if path.hasSuffix("/imports"), request.httpMethod == "POST" {
            let body = try requestBody(request)
            let manifest = try JSONDecoder().decode(KeepsImportManifest.self, from: body)
            manifests.append(manifest)
            disconnected = false
            if legacyUploaded, let saved = manifest.files.first { uploaded.insert(saved.id) }
            events.append("prepare")
            if failPrepare {
                failPrepare = false
                throw URLError(.timedOut)
            }
            return try JSONSerialization.data(withJSONObject: [
                "id": manifest.id.uuidString, "targetPath": manifest.targetPath, "finished": false,
                "files": manifest.files.map { file in
                    ["id": file.id.uuidString, "relativePath": file.relativePath,
                     "fileName": URL(fileURLWithPath: file.relativePath).lastPathComponent,
                     "size": file.size, "uploaded": uploaded.contains(file.id),
                     "skipped": false, "matched": legacyUploaded && uploaded.contains(file.id)] as [String: Any]
                },
            ])
        }
        guard let manifest = manifests.last else { throw URLError(.badServerResponse) }
        if request.httpMethod == "PUT", let file = manifest.files.first(where: { path.hasSuffix($0.id.uuidString) }) {
            #expect(request.value(forHTTPHeaderField: "X-Keeps-Source-SHA256") == nil)
            if disconnected { throw URLError(.fileDoesNotExist) }
            events.append("upload:" + file.relativePath)
            if failUpload && file.relativePath == "nested/b.heic" {
                failUpload = false
                if acceptFailedUpload { uploaded.insert(file.id) }
                throw NSError(domain: "ImportTest", code: 422, userInfo: [NSLocalizedDescriptionKey: "source rejected"])
            }
            uploaded.insert(file.id)
            return Data("{}".utf8)
        }
        if path.hasSuffix("/heartbeat") { return Data("{}".utf8) }
        if path.hasSuffix("/worker/claim") {
            #expect(uploaded.count == manifest.files.count)
            #expect(events.contains("finish"))
            if parallelMedia, !uploaded.isEmpty, claimedMedia < 3 {
                claimedMedia += 1
                let id = "media-\(claimedMedia)"
                events.append("claim:" + id)
                return Data("{\"task\":{\"taskID\":\"\(id)\",\"inputHash\":\"unused\",\"filename\":\"a.nef\",\"generateStandard\":false,\"thumbnailEdge\":512,\"thumbnailQuality\":85}}".utf8)
            }
            if gatedPipeline, !parallelMedia, !uploaded.isEmpty, !claimed {
                claimed = true
                events.append("claim:first")
                return Data("{\"task\":{\"taskID\":\"first\",\"inputHash\":\"unused\",\"filename\":\"a.nef\",\"generateStandard\":false,\"generateBrowse\":true,\"thumbnailEdge\":512,\"thumbnailQuality\":85}}".utf8)
            }
            return Data("{\"task\":null}".utf8)
        }
        if path.hasSuffix("/finish") {
            events.append(request.httpMethod == "GET" ? "status" : "finish")
            #expect(path.contains(manifest.id.uuidString))
            if request.httpMethod == "POST" {
                #expect(URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?.queryItems == [URLQueryItem(name: "async", value: "true")])
            }
            #expect(uploaded.count == manifest.files.count)
            if gatedPipeline {
                progressPolls += 1
                events.append("progress:\(progressPolls)")
                return Data("{\"id\":\"\(manifest.id)\",\"status\":\"thumbnails\",\"completedFiles\":2,\"totalFiles\":2,\"indexedFiles\":\(min(2, progressPolls)),\"indexTotal\":2,\"thumbnailTotal\":2,\"thumbnailCompleted\":0}".utf8)
            }
            if failFinish {
                failFinish = false
                throw URLError(.timedOut)
            }
            if failPublication {
                failPublication = false
                return Data("{\"id\":\"\(manifest.id)\",\"status\":\"failed\",\"completedFiles\":1,\"totalFiles\":2,\"error\":\"publication failed\"}".utf8)
            }
            if publishing, request.httpMethod == "POST" {
                return Data("{\"id\":\"\(manifest.id)\",\"status\":\"publishing\",\"completedFiles\":1,\"totalFiles\":2}".utf8)
            }
            var result: [String: Any] = [
                "id": manifest.id.uuidString, "status": "finished",
                "completedFiles": manifest.files.count, "totalFiles": manifest.files.count,
                "skippedFiles": skipFirst ? 1 : 0, "duplicatePaths": skipFirst ? ["archive/a.nef"] : [],
            ]
            if !skipFirst || manifest.files.count > 1 {
                result["job"] = ["id": "import-job", "folderID": "folder", "libraryID": "test", "path": "incoming", "status": "queued"]
            }
            return try JSONSerialization.data(withJSONObject: result)
        }
        throw URLError(.unsupportedURL)
    }

    private func requestBody(_ request: URLRequest) throws -> Data {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { throw URLError(.badServerResponse) }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count < 0 { throw stream.streamError ?? URLError(.cannotDecodeRawData) }
            if count == 0 { return data }
            data.append(contentsOf: buffer.prefix(count))
        }
    }
}

private final class ImportScenarioRegistry: @unchecked Sendable {
    private let lock = NSLock()
    private var states: [String: ImportScenario] = [:]
    func register(_ state: ImportScenario, host: String) {
        lock.lock(); defer { lock.unlock() }
        states[host] = state
    }
    func state(for host: String) -> ImportScenario? {
        lock.lock(); defer { lock.unlock() }
        return states[host]
    }
}

private final class ImportProtocol: URLProtocol, @unchecked Sendable {
    static let scenarios = ImportScenarioRegistry()
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        do {
            guard let url = request.url, let state = Self.scenarios.state(for: url.host ?? "") else {
                throw URLError(.unsupportedURL)
            }
            if !state.hold(self) { reply(using: state) }
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    func reply(using state: ImportScenario) {
        do {
            let url = request.url!
            let body = try state.respond(to: request)
            client?.urlProtocol(self, didReceive: HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)!, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: body)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }
    override func stopLoading() {
        Self.scenarios.state(for: request.url?.host ?? "")?.stopped(self)
    }
}
