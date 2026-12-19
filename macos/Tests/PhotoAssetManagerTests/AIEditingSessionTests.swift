import Foundation
import Testing
@testable import PhotoAssetManager

@MainActor struct AIEditingSessionTests {
    private func run(_ operation: AIEditingSession.Operation, server: String, timeout: TimeInterval = 10) async throws -> (AIEditingSession, AIEditingProcess.Result) {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let executable = root.appendingPathComponent("server")
        try Data(("#!/bin/sh\n" + server).utf8).write(to: executable)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: executable.path)
        let session = AIEditingSession(operation)
        let result = try await AIEditingProcess().run(session: session, executable: executable, home: root, directory: root, timeout: timeout)
        return (session, result)
    }
    private var turn: AIEditingTurn { AIEditingTurn(model: "test", directory: URL(fileURLWithPath: "/tmp"), prompt: "照片\n第二行") }
    private let handshake = #"""
        read init; echo '{"id":1,"result":{}}'
        read initialized; read thread; echo '{"id":2,"result":{"thread":{"id":"t"}}}'
        read turn; echo '{"id":3,"result":{}}'

        """#

    @Test func turnReturnsFinalReplyAndRefusesApprovals() async throws {
        let server = handshake + #"""
            echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"progress"}}}'
            echo '{"id":"approval","method":"item/commandExecution/requestApproval","params":{}}'
            read refusal; case "$refusal" in *-32601*approval*) ;; *) exit 9;; esac
            echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"final"}}}'
            echo '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
            read eof; exit 0
            """#
        let (session, result) = try await run(.turn(turn), server: server)
        #expect(result.exitCode == 0)
        #expect(session.reply == "final")
    }

    @Test func failedTurnIsClassifiedFromItsErrorOnly() async throws {
        let server = handshake + #"""
            echo '{"method":"item/completed","params":{"item":{"type":"mcpToolCall","id":"401"}}}'
            echo '{"method":"turn/completed","params":{"turn":{"status":"failed","error":{"message":"You have hit your usage limit"}}}}'
            read eof; exit 0
            """#
        let (_, result) = try await run(.turn(turn), server: server)
        #expect(result.exitCode != 0)
        let failure = AIEditingFailure.process(result, job: URL(fileURLWithPath: "/tmp"))
        #expect(failure.message.contains("额度"))
        #expect(!failure.retryable)
    }

    @Test func serverExitBeforeCompletionFails() async throws {
        let (_, result) = try await run(.turn(turn), server: "read init; exit 0\n")
        #expect(result.exitCode != 0)
        #expect(result.failure != nil)
    }

    @Test(arguments: [true, false])
    func loginWaitsForBrowserResult(success: Bool) async throws {
        var opened: URL?
        let server = #"""
            read init; echo '{"id":1,"result":{}}'
            read initialized; read login; echo '{"id":2,"result":{"type":"chatgpt","loginId":"l","authUrl":"https://auth.openai.com/oauth/authorize?state=s"}}'

            """# + "echo '{\"method\":\"account/login/completed\",\"params\":{\"success\":\(success)}}'\nread eof; exit 0\n"
        let (_, result) = try await run(.login { opened = $0 }, server: server)
        #expect(opened?.host == "auth.openai.com")
        #expect((result.exitCode == 0) == success)
    }

    @Test func loginRejectsUnexpectedHost() async throws {
        var opened: URL?
        let server = #"""
            read init; echo '{"id":1,"result":{}}'
            read initialized; read login; echo '{"id":2,"result":{"authUrl":"https://example.com/login"}}'
            read eof; exit 0
            """#
        let (_, result) = try await run(.login { opened = $0 }, server: server)
        #expect(opened == nil)
        #expect(result.exitCode != 0)
    }
}
