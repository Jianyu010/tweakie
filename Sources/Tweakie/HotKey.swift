import Carbon.HIToolbox
import Foundation

/// Global shortcut choices. ⌃⌥Space is not the default because macOS commonly uses it
/// to switch input sources.
enum HotKeyPreset: String, CaseIterable, Identifiable {
    case ctrlOptT, ctrlOptK, optBacktick, ctrlOptSpace

    var id: String { rawValue }

    var title: String {
        switch self {
        case .ctrlOptT: "⌃⌥T"
        case .ctrlOptK: "⌃⌥K"
        case .optBacktick: "⌥`"
        case .ctrlOptSpace: "⌃⌥Space"
        }
    }

    var keyCode: Int {
        switch self {
        case .ctrlOptT: kVK_ANSI_T
        case .ctrlOptK: kVK_ANSI_K
        case .optBacktick: kVK_ANSI_Grave
        case .ctrlOptSpace: kVK_Space
        }
    }

    var modifiers: Int {
        switch self {
        case .optBacktick: optionKey
        default: controlKey | optionKey
        }
    }

    private static let defaultsKey = "hotKey"

    static var current: HotKeyPreset {
        get { UserDefaults.standard.string(forKey: defaultsKey).flatMap(HotKeyPreset.init(rawValue:)) ?? .ctrlOptT }
        set { UserDefaults.standard.set(newValue.rawValue, forKey: defaultsKey) }
    }
}

/// System-wide hotkey via Carbon's RegisterEventHotKey (needs no Accessibility permission).
final class HotKey {
    private var hotKeyRef: EventHotKeyRef?
    private var handlerRef: EventHandlerRef?
    private let action: () -> Void
    /// False when another app already owns this shortcut.
    private(set) var isRegistered = false

    init(_ preset: HotKeyPreset, action: @escaping () -> Void) {
        self.action = action

        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        InstallEventHandler(GetApplicationEventTarget(), { _, _, userData in
            guard let userData else { return noErr }
            Unmanaged<HotKey>.fromOpaque(userData).takeUnretainedValue().action()
            return noErr
        }, 1, &spec, Unmanaged.passUnretained(self).toOpaque(), &handlerRef)

        let id = EventHotKeyID(signature: OSType(0x5457_4B59), id: 1) // 'TWKY'
        let status = RegisterEventHotKey(
            UInt32(preset.keyCode), UInt32(preset.modifiers), id, GetApplicationEventTarget(), 0, &hotKeyRef
        )
        isRegistered = status == noErr
    }

    deinit {
        if let hotKeyRef { UnregisterEventHotKey(hotKeyRef) }
        if let handlerRef { RemoveEventHandler(handlerRef) }
    }
}
