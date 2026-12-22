import Foundation

struct ChatItem: Identifiable {
    enum Kind { case user, assistant, thought, tool }
    let id = UUID()
    let kind: Kind
    var text: String
    var status: String?
    var toolID: String?
    var toolKind: String?
    var detail: String?
    var path: String?
}

extension DesktopModel {
    static func applyTranscriptUpdate(
        _ kind: String, update: [String: Any], isRunning: Bool, to items: inout [ChatItem]
    ) {
        switch kind {
        case "user_message_chunk":
            // A live prompt is already shown optimistically; replay needs this.
            guard !isRunning else { return }
            appendChunk(contentText(update), kind: .user, to: &items)
        case "agent_message_chunk": Self.appendChunk(Self.contentText(update), kind: .assistant, to: &items)
        case "agent_thought_chunk": Self.appendChunk(Self.contentText(update), kind: .thought, to: &items)
        case "tool_call", "tool_call_update":
            applyToolUpdate(update, to: &items)
        default:
            break
        }
    }

    private static func applyToolUpdate(_ update: [String: Any], to items: inout [ChatItem]) {
        let toolID = update["toolCallId"] as? String
        let fields = (update["fields"] as? [String: Any]) ?? [:]
        let title = (fields["title"] as? String) ?? (update["title"] as? String)
        let status = (fields["status"] as? String) ?? (update["status"] as? String)
        let toolKind = (fields["kind"] as? String) ?? (update["kind"] as? String)
        let content = (fields["content"] as? [[String: Any]]) ?? (update["content"] as? [[String: Any]])
        let rawOutput = fields["rawOutput"] ?? update["rawOutput"]
        let rawInput = fields["rawInput"] ?? update["rawInput"]
        let locations = (fields["locations"] as? [[String: Any]]) ?? (update["locations"] as? [[String: Any]])
        let path = locations?.first?["path"] as? String

        let newDetail =
            content.flatMap(Self.toolDetail)
            ?? Self.jsonDetail(rawOutput)
            ?? Self.jsonDetail(rawInput)

        if let toolID, let index = items.firstIndex(where: { $0.toolID == toolID }) {
            if let title { items[index].text = title }
            if let status { items[index].status = status }
            if let toolKind { items[index].toolKind = toolKind }
            if let newDetail, !newDetail.isEmpty { items[index].detail = newDetail }
            if let path { items[index].path = path }
        } else {
            items.append(
                ChatItem(
                    kind: .tool,
                    text: title ?? "Tool call",
                    status: status,
                    toolID: toolID,
                    toolKind: toolKind,
                    detail: newDetail,
                    path: path
                ))
        }
    }

    private static func appendChunk(_ text: String, kind: ChatItem.Kind, to items: inout [ChatItem]) {
        guard !text.isEmpty else { return }
        if let last = items.indices.last, items[last].kind == kind {
            items[last].text += text
        } else {
            items.append(ChatItem(kind: kind, text: text))
        }
    }

    private static func contentText(_ update: [String: Any]) -> String {
        guard let content = update["content"] as? [String: Any] else { return "" }
        switch content["type"] as? String {
        case "text": return content["text"] as? String ?? ""
        case "resource_link": return (content["uri"] as? String).map { "@\($0)" } ?? ""
        case "image": return "[Image]"
        case "audio": return "[Audio]"
        case "resource": return "[Resource]"
        default: return ""
        }
    }

    static func toolDetail(_ blocks: [[String: Any]]) -> String? {
        let parts = blocks.compactMap { block -> String? in
            switch block["type"] as? String {
            case "content":
                if let content = block["content"] as? [String: Any] {
                    if let text = content["text"] as? String { return text }
                    if let type = content["type"] as? String { return "[\(type) content]" }
                } else if let text = block["content"] as? String {
                    return text
                } else if let text = block["text"] as? String {
                    return text
                }
                return nil
            case "diff":
                let path = block["path"] as? String ?? "File"
                let old = block["oldText"] as? String
                let new = block["newText"] as? String ?? ""
                return "\(path)\n\(old.map { "− \($0)\n" } ?? "")+ \(new)"
            case "terminal":
                return (block["terminalId"] as? String).map { "Terminal \($0)" }
            default:
                if let text = block["text"] as? String { return text }
                if let content = block["content"] as? String { return content }
                return Self.jsonDetail(block)
            }
        }
        let joined = parts.joined(separator: "\n\n").trimmingCharacters(in: .whitespacesAndNewlines)
        return joined.isEmpty ? nil : joined
    }

    static func jsonDetail(_ value: Any?) -> String? {
        guard let value, JSONSerialization.isValidJSONObject(value),
            let data = try? JSONSerialization.data(withJSONObject: value, options: [.prettyPrinted, .sortedKeys])
        else {
            return value as? String
        }
        return String(data: data, encoding: .utf8)
    }

}
