import Foundation
import Security

/// The device key, kept in the login keychain (one per server address), never in defaults.
enum Keychain {
    private static let service = "app.mediacore.macos.device-key"

    private static func query(_ account: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
    }

    static func key(for server: String) -> String? {
        var q = query(server)
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess,
              let data = out as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func setKey(_ key: String, for server: String) {
        let data = Data(key.utf8)
        let q = query(server)
        let status = SecItemUpdate(q as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if status == errSecItemNotFound {
            var add = q
            add[kSecValueData as String] = data
            add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
            add[kSecAttrLabel as String] = "Media Core device key"
            SecItemAdd(add as CFDictionary, nil)
        }
    }

    static func removeKey(for server: String) {
        SecItemDelete(query(server) as CFDictionary)
    }
}
