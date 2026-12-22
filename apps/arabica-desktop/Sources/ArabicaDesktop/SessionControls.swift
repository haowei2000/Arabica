import Foundation

struct SessionControlState {
    var configOptions: [[String: Any]] = []
    var modes: [[String: Any]] = []
    var currentModeID: String?
}

enum SessionControlChange {
    case option(id: String, value: String, name: String, valueName: String)
    case mode(id: String, name: String)

    var name: String {
        switch self {
        case .option(_, _, let name, _): return name
        case .mode: return "Mode"
        }
    }

    var label: String {
        switch self {
        case .option(_, _, _, let valueName), .mode(_, let valueName):
            return "\(name): \(valueName)"
        }
    }

    func request(for sessionID: String) -> (method: String, params: [String: Any]) {
        switch self {
        case .option(let id, let value, _, _):
            return ("session/set_config_option", ["sessionId": sessionID, "configId": id, "value": value])
        case .mode(let id, _):
            return ("session/set_mode", ["sessionId": sessionID, "modeId": id])
        }
    }
}
