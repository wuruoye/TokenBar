import Darwin
import Foundation

public enum AntigravityQuotaServiceError: LocalizedError, Sendable {
    case serverUnavailable
    case requestFailed(String)
    case invalidResponse

    public var errorDescription: String? {
        switch self {
        case .serverUnavailable:
            "Antigravity's local language server is not running. Open Antigravity to refresh quota."
        case let .requestFailed(message):
            "Antigravity's local language server refused the quota request: \(message)"
        case .invalidResponse:
            "Antigravity returned quota data TokenBar could not read."
        }
    }
}

/// Reads the quota summary Antigravity's own language server serves on loopback.
///
/// Antigravity 2.x writes its daemon port and CSRF token to
/// `~/.gemini/antigravity/daemon/hub_*.json`. TokenBar reads what Antigravity
/// already recorded and asks the local server on loopback. This never touches
/// `~/.gemini/jetski-standalone-oauth-token` and never contacts Google.
public struct AntigravityQuotaService: QuotaProviding, Sendable {
    public let platform = TokenPlatform.antigravity

    struct DaemonEndpoint: Equatable, Sendable {
        let httpsPort: Int?
        let httpPort: Int?
        let token: String

        init(httpsPort: Int? = nil, httpPort: Int? = nil, token: String) {
            self.httpsPort = httpsPort
            self.httpPort = httpPort
            self.token = token
        }
    }

    private struct DaemonRecord: Decodable {
        let pid: Int32?
        let httpsPort: Int?
        let httpPort: Int?
        let csrfToken: String?
    }

    private static let quotaPath =
        "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary"

    private let loadDaemonEndpoints: @Sendable () -> [DaemonEndpoint]
    private let send: @Sendable (URLRequest) async throws -> (Data, URLResponse)
    private let now: @Sendable () -> Date

    public init(environment: [String: String] = ProcessInfo.processInfo.environment) {
        let daemonDirectory = Self.antigravityHomeURL(environment: environment)
            .appendingPathComponent("daemon", isDirectory: true)
        let loopbackClient = LoopbackLanguageServerHTTPClient()
        self.loadDaemonEndpoints = {
            Self.daemonEndpoints(in: daemonDirectory)
        }
        self.send = { request in try await loopbackClient.data(for: request) }
        self.now = Date.init
    }

    init(
        loadDaemonEndpoints: @escaping @Sendable () -> [DaemonEndpoint] = { [] },
        send: @escaping @Sendable (URLRequest) async throws -> (Data, URLResponse),
        now: @escaping @Sendable () -> Date = Date.init)
    {
        self.loadDaemonEndpoints = loadDaemonEndpoints
        self.send = send
        self.now = now
    }

    public func fetchQuota() async throws -> QuotaSnapshot {
        var daemonError: AntigravityQuotaServiceError?
        for endpoint in self.loadDaemonEndpoints() {
            do {
                return try await self.fetchQuota(endpoint: endpoint)
            } catch let error as AntigravityQuotaServiceError {
                if case .serverUnavailable = error {
                    continue
                }
                daemonError = daemonError ?? error
            }
        }
        throw daemonError ?? AntigravityQuotaServiceError.serverUnavailable
    }

    private func fetchQuota(endpoint: DaemonEndpoint) async throws -> QuotaSnapshot {
        if let httpsPort = endpoint.httpsPort {
            do {
                return try await self.fetchQuota(scheme: "https", port: httpsPort, token: endpoint.token)
            } catch let error as AntigravityQuotaServiceError {
                if case .serverUnavailable = error, let httpPort = endpoint.httpPort {
                    return try await self.fetchQuota(scheme: "http", port: httpPort, token: endpoint.token)
                }
                throw error
            }
        }
        guard let httpPort = endpoint.httpPort else {
            throw AntigravityQuotaServiceError.serverUnavailable
        }
        return try await self.fetchQuota(scheme: "http", port: httpPort, token: endpoint.token)
    }

    private func fetchQuota(scheme: String, port: Int, token: String) async throws -> QuotaSnapshot {
        guard let url = URL(string: "\(scheme)://127.0.0.1:\(port)\(Self.quotaPath)") else {
            throw AntigravityQuotaServiceError.serverUnavailable
        }

        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.timeoutInterval = 10
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.setValue("1", forHTTPHeaderField: "Connect-Protocol-Version")
        request.setValue("close", forHTTPHeaderField: "Connection")
        request.setValue(token, forHTTPHeaderField: "x-codeium-csrf-token")
        request.httpBody = Data("{}".utf8)

        let data: Data
        do {
            let (body, response) = try await self.send(request)
            guard let response = response as? HTTPURLResponse else {
                throw AntigravityQuotaServiceError.invalidResponse
            }
            guard response.statusCode == 200 else {
                throw AntigravityQuotaServiceError.requestFailed(
                    Self.failureMessage(status: response.statusCode, body: body))
            }
            data = body
        } catch let error as AntigravityQuotaServiceError {
            throw error
        } catch {
            throw AntigravityQuotaServiceError.serverUnavailable
        }

        guard let summary = try? JSONDecoder().decode(QuotaSummary.self, from: data),
              let groups = Self.primaryAndSecondaryGroups(in: summary.response.groups)
        else {
            throw AntigravityQuotaServiceError.invalidResponse
        }
        let secondaryGroup = groups.secondary.flatMap { group -> QuotaGroupSnapshot? in
            let session = Self.window(in: group, window: "5h", minutes: 300)
            let weekly = Self.window(in: group, window: "weekly", minutes: 7 * 24 * 60)
            guard session != nil || weekly != nil else { return nil }
            return QuotaGroupSnapshot(
                label: Self.compactGroupLabel(group.displayName),
                session: session,
                weekly: weekly)
        }
        return QuotaSnapshot(
            session: Self.window(in: groups.primary, window: "5h", minutes: 300),
            weekly: Self.window(in: groups.primary, window: "weekly", minutes: 7 * 24 * 60),
            resetCredits: nil,
            updatedAt: self.now(),
            origin: .antigravity,
            secondaryGroup: secondaryGroup)
    }

    /// Antigravity meters Gemini and third-party models as separate pools. Keep
    /// the primary gauges anchored to the Gemini pool and expose the Claude/GPT
    /// pool as the secondary group so the two pools never swap places.
    static func primaryAndSecondaryGroups(
        in groups: [QuotaGroup]) -> (primary: QuotaGroup, secondary: QuotaGroup?)?
    {
        let nonEmpty = groups.filter { !$0.buckets.isEmpty }
        guard !nonEmpty.isEmpty else { return nil }
        let primaryIndex = nonEmpty.firstIndex { group in
            group.buckets.contains { ($0.bucketId ?? "").lowercased().hasPrefix("gemini") }
                || (group.displayName ?? "").localizedCaseInsensitiveContains("gemini")
        } ?? 0
        let primary = nonEmpty[primaryIndex]
        let secondary = nonEmpty.enumerated()
            .first { $0.offset != primaryIndex }?
            .element
        return (primary, secondary)
    }

    private static func compactGroupLabel(_ displayName: String?) -> String {
        guard let trimmed = displayName?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty
        else {
            return "Claude & GPT"
        }
        if trimmed.localizedCaseInsensitiveContains("claude"),
           trimmed.localizedCaseInsensitiveContains("gpt")
        {
            return "Claude & GPT"
        }
        return trimmed
    }

    static func mostConstrainedGroup(in groups: [QuotaGroup]) -> QuotaGroup? {
        groups
            .filter { group in !group.buckets.isEmpty }
            .min { left, right in
                Self.lowestRemainingFraction(left) < Self.lowestRemainingFraction(right)
            }
    }

    private static func lowestRemainingFraction(_ group: QuotaGroup) -> Double {
        group.buckets.map(\.remainingFraction).min() ?? 1
    }

    private static func window(
        in group: QuotaGroup,
        window: String,
        minutes: Int) -> QuotaWindowSnapshot?
    {
        guard let bucket = group.buckets.first(where: { $0.window == window }) else {
            return nil
        }
        let remaining = min(max(bucket.remainingFraction, 0), 1)
        return QuotaWindowSnapshot(
            usedPercent: (1 - remaining) * 100,
            windowMinutes: minutes,
            resetsAt: bucket.resetTime.flatMap(Self.parseDate))
    }

    private static func failureMessage(status: Int, body: Data) -> String {
        let detail = String(data: body.prefix(200), encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard let detail, !detail.isEmpty else { return "HTTP \(status)" }
        return "HTTP \(status): \(detail)"
    }

    /// Returns true if local Antigravity state (`conversation_summaries.db`, `-wal`, or `brain/`)
    /// has been modified at or after `date`, indicating turns may have consumed quota.
    public static func hasLocalActivity(
        since date: Date,
        environment: [String: String] = ProcessInfo.processInfo.environment) -> Bool
    {
        let root = Self.antigravityHomeURL(environment: environment)
        let probes = [
            root.appendingPathComponent("conversation_summaries.db", isDirectory: false),
            root.appendingPathComponent("conversation_summaries.db-wal", isDirectory: false),
            root.appendingPathComponent("brain", isDirectory: true),
        ]
        var latestModified: Date?
        for url in probes {
            if let modified = (try? FileManager.default.attributesOfItem(atPath: url.path))?[.modificationDate] as? Date {
                latestModified = latestModified.map { max($0, modified) } ?? modified
            }
        }
        guard let latestModified else { return true }
        return latestModified >= date
    }

    public static func antigravityHomeURL(
        environment: [String: String] = ProcessInfo.processInfo.environment) -> URL
    {
        if let configured = environment["ANTIGRAVITY_HOME"]?
            .trimmingCharacters(in: .whitespacesAndNewlines),
            !configured.isEmpty
        {
            return URL(fileURLWithPath: configured, isDirectory: true)
        }
        let home = environment["HOME"].flatMap { value -> String? in
            let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        } ?? FileManager.default.homeDirectoryForCurrentUser.path
        return URL(fileURLWithPath: home, isDirectory: true)
            .appendingPathComponent(".gemini/antigravity", isDirectory: true)
    }

    public static func antigravityConfigURL(
        environment: [String: String] = ProcessInfo.processInfo.environment) -> URL
    {
        if let configured = environment["ANTIGRAVITY_CONFIG_DIR"]?
            .trimmingCharacters(in: .whitespacesAndNewlines),
            !configured.isEmpty
        {
            return URL(fileURLWithPath: configured, isDirectory: true)
        }
        let home = environment["HOME"].flatMap { value -> String? in
            let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        } ?? FileManager.default.homeDirectoryForCurrentUser.path
        return URL(fileURLWithPath: home, isDirectory: true)
            .appendingPathComponent(".gemini/config", isDirectory: true)
    }

    /// Calls a public `/product.v1.ConversationService/<method>` RPC on the live local
    /// Antigravity language server (`daemon/hub_*.json`), returning `nil` if offline.
    public static func callPublicConversationServiceSync(
        method: String,
        payload: [String: Any],
        antigravityHome: URL,
        timeout: TimeInterval = 0.6) -> [String: Any]?
    {
        let daemonDir = antigravityHome.appendingPathComponent("daemon", isDirectory: true)
        guard let bodyData = try? JSONSerialization.data(withJSONObject: payload) else {
            return nil
        }
        let session = URLSession(configuration: EphemeralHTTPTransport.configuration(bypassesProxy: true))
        defer { session.finishTasksAndInvalidate() }

        for endpoint in Self.daemonEndpoints(in: daemonDir) {
            guard let httpPort = endpoint.httpPort,
                  let url = URL(string: "http://127.0.0.1:\(httpPort)/product.v1.ConversationService/\(method)")
            else {
                continue
            }
            var request = URLRequest(url: url, timeoutInterval: timeout)
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.setValue("1", forHTTPHeaderField: "Connect-Protocol-Version")
            request.setValue(endpoint.token, forHTTPHeaderField: "x-antigravity-csrf-token")
            request.setValue(endpoint.token, forHTTPHeaderField: "x-codeium-csrf-token")
            request.httpBody = bodyData

            let box = SyncResponseBox()
            let semaphore = DispatchSemaphore(value: 0)
            let task = session.dataTask(with: request) { data, response, _ in
                if let httpResponse = response as? HTTPURLResponse,
                   (200 ... 299).contains(httpResponse.statusCode)
                {
                    box.data = data
                }
                semaphore.signal()
            }
            task.resume()
            if semaphore.wait(timeout: .now() + timeout + 0.1) == .timedOut {
                task.cancel()
                continue
            }
            if let data = box.data,
               let object = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            {
                return object
            }
        }
        return nil
    }

    public static func projectWorkspacePath(projectID: String, configDirectory: URL) -> String? {
        let trimmedID = projectID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedID.isEmpty else { return nil }
        let projectsDir = configDirectory.appendingPathComponent("projects", isDirectory: true)
        let directURL = projectsDir.appendingPathComponent("\(trimmedID).json", isDirectory: false)
        var candidateURLs: [URL] = [directURL]
        if !FileManager.default.fileExists(atPath: directURL.path),
           let files = try? FileManager.default.contentsOfDirectory(
               at: projectsDir,
               includingPropertiesForKeys: nil,
               options: [.skipsHiddenFiles])
        {
            candidateURLs.append(contentsOf: files.filter { $0.pathExtension == "json" })
        }
        for url in candidateURLs {
            guard let data = try? Data(contentsOf: url),
                  let object = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            else {
                continue
            }
            let fileID = (object["id"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                ?? url.deletingPathExtension().lastPathComponent
            guard fileID == trimmedID else { continue }
            let resources = ((object["projectResources"] as? [String: Any])?["resources"] as? [[String: Any]]) ?? []
            for resource in resources {
                let rawURI = (resource["folderUri"] as? String)
                    ?? ((resource["gitFolder"] as? [String: Any])?["folderUri"] as? String)
                guard let trimmedURI = rawURI?.trimmingCharacters(in: .whitespacesAndNewlines),
                      !trimmedURI.isEmpty
                else {
                    continue
                }
                if let parsed = URL(string: trimmedURI), parsed.isFileURL, !parsed.path.isEmpty {
                    return parsed.path
                }
            }
        }
        return nil
    }

    static func daemonEndpoints(
        in directory: URL,
        isLanguageServerProcess: (Int32) -> Bool = Self.isLanguageServerProcess) -> [DaemonEndpoint]
    {
        let keys: [URLResourceKey] = [.contentModificationDateKey, .fileSizeKey, .isRegularFileKey]
        let files = (try? FileManager.default.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: keys,
            options: [.skipsHiddenFiles])) ?? []
        let candidates = files.compactMap { url -> (url: URL, modifiedAt: Date, isHub: Bool)? in
            guard url.pathExtension == "json",
                  let values = try? url.resourceValues(forKeys: Set(keys)),
                  values.isRegularFile == true,
                  (values.fileSize ?? .max) <= 64 * 1024
            else {
                return nil
            }
            return (
                url,
                values.contentModificationDate ?? .distantPast,
                url.lastPathComponent.hasPrefix("hub_"))
        }.sorted { left, right in
            if left.isHub != right.isHub {
                return left.isHub && !right.isHub
            }
            return left.modifiedAt > right.modifiedAt
        }
        let decoder = JSONDecoder()
        var seen = Set<String>()
        var endpoints: [DaemonEndpoint] = []
        for candidate in candidates {
            guard let data = try? Data(contentsOf: candidate.url),
                  let record = try? decoder.decode(DaemonRecord.self, from: data),
                  let pid = record.pid,
                  isLanguageServerProcess(pid),
                  let token = record.csrfToken?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !token.isEmpty
            else {
                continue
            }
            let httpsPort = record.httpsPort.flatMap { (1 ... 65_535).contains($0) ? $0 : nil }
            let httpPort = record.httpPort.flatMap { (1 ... 65_535).contains($0) ? $0 : nil }
            guard httpsPort != nil || httpPort != nil else { continue }
            let key = "\(httpsPort ?? 0):\(httpPort ?? 0)"
            if seen.insert(key).inserted {
                endpoints.append(DaemonEndpoint(httpsPort: httpsPort, httpPort: httpPort, token: token))
            }
        }
        return endpoints
    }

    private static func isLanguageServerExecutableName(_ name: String) -> Bool {
        let lower = name.lowercased()
        return lower == "language_server" || lower.hasPrefix("language_server_")
    }

    private static func isLanguageServerProcess(_ pid: Int32) -> Bool {
        guard pid > 0 else { return false }
        guard kill(pid, 0) == 0 || errno == EPERM else { return false }
        var path = [CChar](repeating: 0, count: Int(MAXPATHLEN))
        guard proc_pidpath(pid, &path, UInt32(path.count)) > 0 else { return false }
        let fullPath = String(
            decoding: path.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) },
            as: UTF8.self)
        let basename = URL(fileURLWithPath: fullPath).lastPathComponent
        return Self.isLanguageServerExecutableName(basename)
    }

    private static func parseDate(_ value: String) -> Date? {
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return fractional.date(from: value) ?? ISO8601DateFormatter().date(from: value)
    }
}

extension AntigravityQuotaService {
    struct QuotaSummary: Decodable {
        let response: QuotaResponse
    }

    struct QuotaResponse: Decodable {
        let groups: [QuotaGroup]
    }

    struct QuotaGroup: Decodable {
        let displayName: String?
        let buckets: [QuotaBucket]
    }

    struct QuotaBucket: Decodable {
        let bucketId: String?
        let window: String?
        let remainingFraction: Double
        let resetTime: String?
    }
}

private final class SyncResponseBox: @unchecked Sendable {
    var data: Data?
}

private final class LoopbackLanguageServerHTTPClient: @unchecked Sendable {
    private let session: URLSession

    init() {
        self.session = URLSession(
            configuration: EphemeralHTTPTransport.configuration(bypassesProxy: true),
            delegate: LoopbackLanguageServerTLSDelegate(),
            delegateQueue: nil)
    }

    func data(for request: URLRequest) async throws -> (Data, URLResponse) {
        try await self.session.data(for: request)
    }
}

private final class LoopbackLanguageServerTLSDelegate: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    func urlSession(
        _: URLSession,
        task _: URLSessionTask,
        willPerformHTTPRedirection _: HTTPURLResponse,
        newRequest _: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void)
    {
        completionHandler(nil)
    }

    func urlSession(
        _: URLSession,
        task _: URLSessionTask,
        didReceive challenge: URLAuthenticationChallenge,
        completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void)
    {
        guard challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              challenge.protectionSpace.host == "127.0.0.1",
              let serverTrust = challenge.protectionSpace.serverTrust
        else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        completionHandler(.useCredential, URLCredential(trust: serverTrust))
    }
}
