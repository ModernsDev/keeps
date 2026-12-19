import AuthenticationServices
import SwiftUI

public struct KeepsAccountView: View {
    private let configuration: KeepsConfiguration?
    private let isBusy: Bool
    private let account: KeepsAccount
    private let connect: @MainActor (KeepsConfiguration) async -> Void
    @Environment(\.webAuthenticationSession) private var webAuthenticationSession
    @State private var info: KeepsAccountInfo?
    @State private var listing: KeepsDirectoryListing?
    @State private var isLoading = false
    @State private var error: String?

    public init(configuration: KeepsConfiguration?, isBusy: Bool, account: KeepsAccount = .shared,
                connect: @escaping @MainActor (KeepsConfiguration) async -> Void) {
        self.configuration = configuration
        self.isBusy = isBusy
        self.account = account
        self.connect = connect
    }

    public var body: some View {
        Group {
            Section("账户") {
                HStack {
                    if let info {
                        LabeledContent(info.email) {
                            Button("退出登录", role: .destructive) { perform { await signOut() } }
                        }
                    } else {
                        Button { perform { try await signIn() } } label: {
                            Label("使用 Google 登录", systemImage: "person.crop.circle")
                        }.accessibilityIdentifier("google-sign-in")
                    }
                }
                .task { await restore() }
                if isLoading { ProgressView().controlSize(.small) }
                if let error {
                    Text(error).font(.caption).foregroundStyle(.red).textSelection(.enabled)
                        .accessibilityIdentifier("account-error")
                }
            }
            if info != nil, let listing {
                ForEach(listing.families) { family in
                    Section {
                        ForEach(listing.libraries.filter { $0.familyID == family.id }) { library in
                            Button { Task { await connect(library.configuration) } } label: {
                                HStack {
                                    Label(library.name, systemImage: "photo.on.rectangle")
                                    Spacer()
                                    if library.configuration == configuration { Image(systemName: "checkmark") }
                                }.contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .disabled(library.configuration == configuration)
                            .accessibilityIdentifier("cloud-library-" + library.id)
                        }
                    } header: { Text(family.name) } footer: { Text(family.members.joined(separator: "、")) }
                }
            }
        }
        .disabled(isLoading || isBusy)
    }

    private func perform(_ action: @escaping @MainActor () async throws -> Void) {
        Task { await run(action) }
    }

    private func run(_ action: @MainActor () async throws -> Void) async {
        isLoading = true
        error = nil
        defer { isLoading = false }
        do { try await action() }
        catch KeepsAccount.Failure.cancelled {}
        catch let error as URLError where error.code == .cancelled {}
        catch {
            self.error = error.localizedDescription
            info = try? await account.current()
        }
    }

    private func restore() async {
        repeat {
            await run {
                info = try await account.current()
                if info != nil { listing = try await account.directory() }
            }
            guard info != nil, listing == nil else { return }
            try? await Task.sleep(for: .seconds(10))
        } while !Task.isCancelled
    }

    private func signIn() async throws {
        let browser = webAuthenticationSession
        let result = try await account.signIn { @MainActor url in
            try await browser.authenticate(using: url, callbackURLScheme: KeepsAccount.callbackScheme)
        }
        info = result.account
        listing = result
        if result.libraries.count == 1, let library = result.libraries.first, library.configuration != configuration {
            await connect(library.configuration)
        }
    }

    private func signOut() async {
        do {
            try await account.signOut()
            info = nil
            listing = nil
        } catch {
            info = try? await account.current()
            if info == nil { listing = nil }
            self.error = (info == nil ? "已在本机退出，但服务器会话未能注销：" : "退出失败：") + error.localizedDescription
        }
    }
}
