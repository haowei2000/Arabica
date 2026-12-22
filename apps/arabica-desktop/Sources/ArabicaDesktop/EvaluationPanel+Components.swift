import AppKit
import SwiftUI

extension EvaluationPanel {
    // MARK: - Reusable Components

    @ViewBuilder
    func policyDetailsList(_ policy: EvaluationSnapshot.PolicyRecord.PolicyDetails, activatedAt: String? = nil) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            policyParamRow("Default model", value: policy.default_model, isCode: true)
            if let err = policy.after_tool_error {
                policyParamRow("After error", value: err, isCode: true)
            }
            if let succ = policy.after_tool_success {
                policyParamRow("After success", value: succ, isCode: true)
            }
            if let rec = policy.recovery_model {
                policyParamRow("Recovery", value: rec, isCode: true)
            }
            if let steps = policy.recovery_after_no_progress_steps {
                policyParamRow("Recovery after", value: "\(steps) steps", isCode: true)
            }
            if let dwell = policy.minimum_model_dwell_steps {
                policyParamRow("Min dwell", value: "\(dwell) steps", isCode: true)
            }
            if let activatedAt {
                policyParamRow("Activated", value: activatedAt, isCode: true)
            }
            if let routes = policy.tool_routes, !routes.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Tool routes")
                        .font(AppFont.sans(10.5, weight: .medium))
                        .foregroundStyle(Palette.muted)
                        .padding(.top, 2)
                    ForEach(routes) { r in
                        HStack(spacing: 4) {
                            Text(r.id)
                                .font(AppFont.code(10.5, weight: .medium))
                                .foregroundStyle(Palette.ink)
                            Image(systemName: "arrow.right")
                                .font(AppFont.sans(8.5))
                                .foregroundStyle(Palette.subtle)
                            Text(r.model)
                                .font(AppFont.code(10.5))
                                .foregroundStyle(Palette.muted)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Spacer(minLength: 0)
                        }
                        .padding(.horizontal, 7)
                        .padding(.vertical, 3)
                        .background(Palette.raised, in: RoundedRectangle(cornerRadius: 5, style: .continuous))
                    }
                }
            }
        }
    }

    func policyParamRow(_ label: String, value: String, isCode: Bool = false) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(label)
                .font(AppFont.sans(11))
                .foregroundStyle(Palette.muted)
                .lineLimit(1)
            Spacer(minLength: 4)
            Text(value)
                .font(isCode ? AppFont.code(11) : AppFont.sans(11, weight: .medium))
                .foregroundStyle(Palette.ink)
                .lineLimit(1)
                .truncationMode(.middle)
        }
    }

    func banner(icon: String, iconColor: Color, text: String, onDismiss: (() -> Void)? = nil) -> some View {
        HStack(alignment: .top, spacing: 7) {
            Image(systemName: icon)
                .font(AppFont.sans(12))
                .foregroundStyle(iconColor)
            Text(text)
                .font(AppFont.sans(11.5))
                .foregroundStyle(Palette.ink)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            if let onDismiss {
                Button(action: onDismiss) {
                    Image(systemName: "xmark")
                        .font(AppFont.sans(9.5, weight: .semibold))
                        .foregroundStyle(Palette.muted)
                        .frame(width: 18, height: 18)
                }
                .buttonStyle(.plain)
                .help("Dismiss message")
                .accessibilityLabel("Dismiss message")
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Palette.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Palette.rule, lineWidth: 1)
        )
    }

    @ViewBuilder
    func cardContainer<Content: View>(
        accentBorder: Color? = nil,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            content()
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Palette.card, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .stroke(accentBorder ?? Palette.rule, lineWidth: 1)
        )
    }

    func humanReadableMetric(_ metric: String) -> String {
        switch metric {
        case "complex_category_failure_rate":
            return "Failure Rate in Complex Tasks"
        case "tool_failure_rate":
            return "Tool Failure Rate"
        case "no_progress_steps":
            return "Steps Without Progress"
        case "dwell_oscillation":
            return "Model Oscillation"
        default:
            return metric.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    func statusBadge(_ status: String, tint: Color? = nil) -> some View {
        let color: Color = tint ?? {
            switch status.lowercased() {
            case "active": return .green
            case "approved": return .orange
            case "evaluated": return .purple
            case "candidate": return .blue
            case "rejected": return .red
            default: return Palette.muted
            }
        }()
        return Text(status.uppercased())
            .font(AppFont.sans(9.5, weight: .bold))
            .monospacedDigit()
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.14), in: Capsule())
            .foregroundStyle(color)
    }

    func actionLabel(_ action: String) -> String {
        action == "quick_apply" ? "Quick Apply" : action.capitalized
    }

    func elapsed(_ value: UInt64?) -> String {
        EvaluationInspectorLogic.formatElapsed(value)
    }
}
