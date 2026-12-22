import AppKit
import SwiftUI

struct RunScoringSheet: View {
    let run: EvaluationSnapshot.Run
    @ObservedObject var model: EvaluationModel
    @Environment(\.dismiss) private var dismiss

    @State private var taskId: String
    @State private var criteria: [RunScoreCriterionDraft]
    @State private var validationMessage: String?

    init(run: EvaluationSnapshot.Run, model: EvaluationModel) {
        self.run = run
        self.model = model
        let defaultTask = run.acceptance?.task_id ?? "run-\(String(run.id.prefix(8)))"
        _taskId = State(initialValue: defaultTask)
        _criteria = State(initialValue: [
            RunScoreCriterionDraft(criterionId: "check-1", kind: .outputContains, value: "", required: true)
        ])
    }

    private var observedToolNames: [String] {
        Array(Set((run.snapshot.tools ?? []).map(\.name))).sorted()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Score Run \(String(run.id.prefix(8)))")
                        .font(AppFont.sans(15, weight: .semibold))
                    Text("Evaluate this terminal run with deterministic acceptance checks.")
                        .font(AppFont.sans(11.5))
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }

            Form {
                Section("Specification") {
                    TextField("Task ID", text: $taskId)
                        .textFieldStyle(.roundedBorder)

                    HStack(spacing: 6) {
                        Text("Presets")
                            .font(AppFont.sans(11))
                            .foregroundStyle(.secondary)
                        ForEach(RunScorePreset.allCases) { preset in
                            Button(preset.rawValue) {
                                criteria = EvaluationInspectorLogic.presetCriteria(for: run, preset: preset)
                                validationMessage = nil
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.mini)
                        }
                        Spacer()
                    }
                }

                Section {
                    ForEach($criteria) { $criterion in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 8) {
                                TextField("Criterion ID", text: $criterion.criterionId)
                                    .textFieldStyle(.roundedBorder)
                                    .frame(maxWidth: 150)

                                Picker("Check", selection: $criterion.kind) {
                                    ForEach(RunScoreCheckKind.allCases) { kind in
                                        Text(kind.label).tag(kind)
                                    }
                                }
                                .labelsHidden()
                                .frame(maxWidth: 160)

                                Toggle("Required", isOn: $criterion.required)
                                    .toggleStyle(.checkbox)

                                Spacer()

                                if criteria.count > 1 {
                                    Button(role: .destructive) {
                                        criteria.removeAll { $0.id == criterion.id }
                                    } label: {
                                        Image(systemName: "trash")
                                    }
                                    .buttonStyle(.borderless)
                                }
                            }

                            TextField(criterion.kind.placeholder, text: $criterion.value)
                                .textFieldStyle(.roundedBorder)

                            if criterion.kind == .toolSucceeded, !observedToolNames.isEmpty {
                                ScrollView(.horizontal, showsIndicators: false) {
                                    HStack(spacing: 4) {
                                        Text("Observed:")
                                            .font(AppFont.sans(10))
                                            .foregroundStyle(.secondary)
                                        ForEach(observedToolNames, id: \.self) { toolName in
                                            Button(toolName) {
                                                criterion.value = toolName
                                            }
                                            .buttonStyle(.bordered)
                                            .controlSize(.mini)
                                        }
                                    }
                                }
                            }
                        }
                        .padding(.vertical, 4)
                    }

                    Button {
                        criteria.append(
                            RunScoreCriterionDraft(
                                criterionId: "check-\(criteria.count + 1)",
                                kind: .outputContains,
                                value: "",
                                required: true
                            )
                        )
                    } label: {
                        Label("Add Criterion", systemImage: "plus")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                } header: {
                    Text("Acceptance Criteria")
                }
            }
            .formStyle(.grouped)

            if let validationMessage {
                Label(validationMessage, systemImage: "exclamationmark.triangle.fill")
                    .font(AppFont.sans(11.5))
                    .foregroundStyle(.orange)
            }

            HStack {
                Spacer()
                Button {
                    submit()
                } label: {
                    if model.isMutating {
                        ProgressView().controlSize(.small)
                    } else {
                        Text("Run Score")
                    }
                }
                .buttonStyle(.borderedProminent)
                .disabled(model.isMutating)
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(16)
        .frame(width: 560, height: 460)
    }

    private func submit() {
        switch EvaluationInspectorLogic.buildAcceptanceSpecPayload(taskId: taskId, criteria: criteria) {
        case .failure(let error):
            validationMessage = error.localizedDescription
        case .success:
            validationMessage = nil
            Task {
                let ok = await model.scoreRun(runId: run.id, taskId: taskId, criteria: criteria)
                if ok {
                    dismiss()
                } else {
                    validationMessage = model.error ?? "Failed to score run."
                }
            }
        }
    }
}
