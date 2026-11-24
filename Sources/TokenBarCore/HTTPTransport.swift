import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

protocol TokenBarHTTPTransport: Sendable {
    func response(for request: URLRequest) async throws -> TokenBarHTTPResponse
    func response(
        for request: URLRequest,
        maximumBodyBytes: Int) async throws -> TokenBarHTTPResponse
}

extension TokenBarHTTPTransport {
    func response(
        for request: URLRequest,
        maximumBodyBytes: Int) async throws -> TokenBarHTTPResponse
    {
        let response = try await self.response(for: request)
        guard response.data.count <= maximumBodyBytes else {
            throw TokenBarHTTPTransportError.responseTooLarge
        }
        return response
    }
}

enum TokenBarHTTPTransportError: Error {
    case responseTooLarge
}

struct TokenBarHTTPResponse: Sendable {
    let data: Data
    let statusCode: Int
}

final class EphemeralHTTPTransport: TokenBarHTTPTransport, @unchecked Sendable {
    private let session: URLSession

    init(
        allowsSameOriginRedirects: Bool = true,
        bypassesProxy: Bool = false)
    {
        let configuration = Self.configuration(bypassesProxy: bypassesProxy)
        let delegate = SameOriginRedirectDelegate(
            allowsSameOriginRedirects: allowsSameOriginRedirects)
        self.session = URLSession(configuration: configuration, delegate: delegate, delegateQueue: nil)
    }

    static func configuration(bypassesProxy: Bool) -> URLSessionConfiguration {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.urlCache = nil
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        configuration.httpCookieStorage = nil
        configuration.httpShouldSetCookies = false
        configuration.urlCredentialStorage = nil
        if bypassesProxy {
            configuration.connectionProxyDictionary = [:]
        }
        return configuration
    }

    func response(for request: URLRequest) async throws -> TokenBarHTTPResponse {
        let (data, response) = try await self.session.data(for: request)
        guard let response = response as? HTTPURLResponse else {
            throw URLError(.badServerResponse)
        }
        return TokenBarHTTPResponse(data: data, statusCode: response.statusCode)
    }

    func response(
        for request: URLRequest,
        maximumBodyBytes: Int) async throws -> TokenBarHTTPResponse
    {
        let (bytes, response) = try await self.session.bytes(for: request)
        guard let response = response as? HTTPURLResponse else {
            throw URLError(.badServerResponse)
        }
        if response.expectedContentLength > Int64(maximumBodyBytes) {
            throw TokenBarHTTPTransportError.responseTooLarge
        }
        var data = Data()
        if response.expectedContentLength > 0 {
            data.reserveCapacity(min(Int(response.expectedContentLength), maximumBodyBytes))
        }
        for try await byte in bytes {
            guard data.count < maximumBodyBytes else {
                throw TokenBarHTTPTransportError.responseTooLarge
            }
            data.append(byte)
        }
        return TokenBarHTTPResponse(data: data, statusCode: response.statusCode)
    }
}

final class SameOriginRedirectDelegate: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    private let allowsSameOriginRedirects: Bool

    init(allowsSameOriginRedirects: Bool = true) {
        self.allowsSameOriginRedirects = allowsSameOriginRedirects
    }

    func urlSession(
        _: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection _: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void)
    {
        guard self.allowsSameOriginRedirects,
              let originalURL = task.originalRequest?.url,
              let redirectedURL = request.url,
              Self.allowsRedirect(from: originalURL, to: redirectedURL)
        else {
            completionHandler(nil)
            return
        }
        completionHandler(request)
    }

    static func allowsRedirect(from originalURL: URL, to redirectedURL: URL) -> Bool {
        originalURL.scheme?.lowercased() == "https"
            && redirectedURL.scheme?.lowercased() == "https"
            && Self.origin(of: originalURL) == Self.origin(of: redirectedURL)
    }

    private static func origin(of url: URL) -> String {
        let port = url.port ?? (url.scheme?.lowercased() == "https" ? 443 : -1)
        return "\(url.scheme?.lowercased() ?? "")://\(url.host?.lowercased() ?? ""):\(port)"
    }
}
