import SwiftUI

/// Add a task, or rename one and edit a manual task's notes and link.
struct TaskEditor: View {
    let editing: Editing

    @Environment(TrayModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var title = ""
    @State private var notes = ""
    @State private var link = ""
    @State private var loaded = false
    /// Set once saved, so a second tap while the sheet closes does nothing.
    @State private var saved = false
    @FocusState private var titleFocused: Bool

    private var existing: TrayTask? {
        if case .task(let id) = editing { return model.store.task(id) }
        return nil
    }

    private var isNew: Bool {
        if case .new = editing { return true }
        return false
    }

    /// The task being edited was deleted, say from another device.
    private var gone: Bool { !isNew && existing == nil }

    /// Whether the task was manual when the sheet opened, so a task that
    /// goes away keeps its form.
    @State private var wasManual = true

    private var manual: Bool { existing?.isManual ?? wasManual }

    var body: some View {
        NavigationStack {
            Form {
                if gone {
                    Section {
                        Label("This task was deleted.", systemImage: "trash")
                            .foregroundStyle(Palette.warning)
                    }
                }
                Section {
                    TextField("Title", text: $title, axis: .vertical)
                        .focused($titleFocused)
                        .submitLabel(.done)
                }
                if manual {
                    Section("Notes") {
                        TextField("Notes", text: $notes, axis: .vertical)
                            .lineLimit(3...10)
                    }
                    Section("Link") {
                        TextField("https://", text: $link)
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                    }
                } else if let r = existing?.remote {
                    Section {
                        LabeledContent("Item", value: r.label)
                        if let original = existing?.remoteTitle, original != title {
                            LabeledContent("Title on GitHub", value: original)
                        }
                    } footer: {
                        Text("A rename stays until the title changes on GitHub.")
                    }
                }
            }
            .scrollContentBackground(.hidden)
            .background(Palette.bg)
            .navigationTitle(isNew ? "New Task" : (manual ? "Edit Task" : "Rename"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(isNew ? "Add" : "Save") { save() }
                        .disabled(
                            gone || title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            .onAppear(perform: load)
        }
        .presentationDetents(manual ? [.large] : [.medium])
    }

    private func load() {
        guard !loaded else { return }
        loaded = true
        if let t = existing {
            wasManual = t.isManual
            title = t.title
            notes = t.notes
            link = t.link ?? ""
        } else {
            titleFocused = true
        }
    }

    private func save() {
        guard !saved, !gone else { return }
        guard let t = existing else {
            if model.run(.add(title: title, notes: notes, link: link)) {
                saved = true
                dismiss()
            }
            return
        }
        guard model.run(.rename(id: t.id, title: title)) else { return }
        if manual {
            model.run(.editManual(id: t.id, notes: notes, link: link))
        }
        saved = true
        dismiss()
    }
}
