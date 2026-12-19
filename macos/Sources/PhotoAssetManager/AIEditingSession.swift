import Foundation

struct AIEditingTurn {
    let model: String
    let directory: URL
    let prompt: String
    var images: [URL] = []
    var schema: [String: Any]?
    var mcpServers: [String: Any] = [:]

    var thread: [String: Any] {
        var features: [String: Any] = ["skip_host_skill_discovery": true]
        for feature in ["shell_tool", "unified_exec", "apps", "hooks", "plugins", "remote_plugin", "skill_search"] {
            features[feature] = false
        }
        return ["model": model, "cwd": directory.path, "ephemeral": true, "sandbox": "read-only", "approvalPolicy": "never",
                "config": ["model_reasoning_effort": "low", "web_search": "disabled", "project_doc_max_bytes": 0,
                           "features": features, "mcp_servers": mcpServers] as [String: Any]]
    }

    func start(threadID: String) -> [String: Any] {
        var parameters: [String: Any] = ["threadId": threadID,
            "input": [["type": "text", "text": prompt]] + images.map { ["type": "localImage", "path": $0.path] }]
        if let schema { parameters["outputSchema"] = schema }
        return parameters
    }
}

/// One app-server process serves one operation, so cancellation and timeout stay process-scoped.
@MainActor final class AIEditingSession {
    enum Operation {
        case login(openURL: (URL) -> Void)
        case logout
        case turn(AIEditingTurn)
    }
    private enum Request: Int { case initialize = 1, operation, turn }

    private let operation: Operation
    private(set) var isFinished = false
    private(set) var reply: String?
    private(set) var failure: String?

    init(_ operation: Operation) { self.operation = operation }

    static func message(_ value: [String: Any]) throws -> String {
        String(decoding: try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys, .withoutEscapingSlashes]), as: UTF8.self) + "\n"
    }

    private func request(_ id: Request, _ method: String, _ parameters: [String: Any] = [:]) throws -> String {
        try Self.message(["id": id.rawValue, "method": method, "params": parameters])
    }

    func start() throws -> String {
        try request(.initialize, "initialize", [
            "clientInfo": ["name": "keeps", "title": "Keeps", "version": Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "0"],
            "capabilities": ["optOutNotificationMethods": ["item/agentMessage/delta"]]])
    }

    /// Returns the messages to send in response to one server line.
    func consume(_ line: String) throws -> String? {
        guard !isFinished, let message = try JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any] else { return nil }
        if let method = message["method"] as? String {
            if let id = message["id"] {
                // Keeps grants no interactive approvals; refusing prevents the server from waiting forever.
                return try Self.message(["id": id, "error": ["code": -32601, "message": "Unsupported by Keeps: \(method)"]])
            }
            try handle(method, message["params"] as? [String: Any] ?? [:])
            return nil
        }
        guard let id = (message["id"] as? Int).flatMap(Request.init(rawValue:)) else { return nil }
        if let error = message["error"] {
            finish(failure: try Self.message(["error": error]))
            return nil
        }
        let result = message["result"] as? [String: Any] ?? [:]
        switch id {
        case .initialize:
            let next: String
            switch operation {
            case .login: next = try request(.operation, "account/login/start", ["type": "chatgpt"])
            case .logout: next = try request(.operation, "account/logout")
            case .turn(let turn): next = try request(.operation, "thread/start", turn.thread)
            }
            return try Self.message(["method": "initialized"]) + next
        case .operation:
            switch operation {
            case .login(let openURL):
                guard let text = result["authUrl"] as? String, let url = AIEditingSettingsStore.authorizationURL(in: text) else {
                    finish(failure: "login response has no OpenAI authorization URL")
                    return nil
                }
                openURL(url)
            case .logout: finish()
            case .turn(let turn):
                guard let thread = result["thread"] as? [String: Any], let threadID = thread["id"] as? String else {
                    finish(failure: "thread/start response has no thread ID")
                    return nil
                }
                return try request(.turn, "turn/start", turn.start(threadID: threadID))
            }
        case .turn: break
        }
        return nil
    }

    private func handle(_ method: String, _ parameters: [String: Any]) throws {
        switch method {
        case "account/login/completed":
            if parameters["success"] as? Bool == true { finish() }
            else { finish(failure: parameters["error"] as? String ?? "login failed") }
        case "item/completed":
            if let item = parameters["item"] as? [String: Any], item["type"] as? String == "agentMessage",
               let text = item["text"] as? String { reply = text }
        case "turn/completed":
            let turn = parameters["turn"] as? [String: Any] ?? [:]
            guard turn["status"] as? String == "completed" else {
                finish(failure: try Self.message(["error": turn["error"] ?? NSNull(), "status": turn["status"] ?? NSNull()]))
                return
            }
            if reply == nil { finish(failure: "turn completed without a reply") } else { finish() }
        default: break
        }
    }

    private func finish(failure: String? = nil) { self.failure = failure; isFinished = true }
}

extension AIEditingProcess {
    func run(session: AIEditingSession, executable: URL, home: URL, directory: URL,
             timeout: TimeInterval, onEvent: ((String) -> Void)? = nil) async throws -> Result {
        var protocolError: Error?
        let result = try await run(executable: executable, arguments: [], home: home, directory: directory,
            input: session.start(), keepInputOpen: true, timeout: timeout, onEvent: { line in
                onEvent?(line)
                guard protocolError == nil else { return }
                do {
                    if let message = try session.consume(line) { try self.send(message) }
                    if session.isFinished { try self.closeInput() }
                } catch {
                    protocolError = error
                    self.cancel()
                }
            }, cancellationError: { protocolError })
        if session.isFinished && session.failure == nil { return result }
        let interruption = protocolError.map { ": " + String(reflecting: $0) } ?? ""
        return Result(exitCode: result.exitCode == 0 ? 1 : result.exitCode, output: result.output, errors: result.errors,
                      failure: session.failure ?? "codex-app-server exited before completing the request" + interruption)
    }
}
