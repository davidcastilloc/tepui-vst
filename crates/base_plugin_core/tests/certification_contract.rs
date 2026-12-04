//! Suite de certificación universal (`GATE-04`) sobre el motor de referencia `StereoDriveFilterEffect`.

#[allow(unused_imports)]
use base_plugin_core::contract_harness::{DspImpact, TestSignal};
use base_plugin_core::declare_plugin_contract;
use base_plugin_core::reference_engines::StereoDriveFilterEffect;

const REFERENCE_HTML: &str = r#"
<div id="plugin-root" data-skin="minimal">
  <div id="knob-drive" data-param="0"></div>
  <div id="knob-cutoff" data-param="1"></div>
  <div id="knob-mix" data-param="2"></div>
  <button id="btn-bypass" data-param="3"></button>
</div>
"#;

const REFERENCE_CSS: &str = r#"
[data-skin="minimal"] { --bg-primary: #f4f4f2; }
[data-skin="dark"] { --bg-primary: #121316; }
[data-skin="retro"] { --bg-primary: #d9d2c5; }
[data-skin="synth70"] { --bg-primary: #1b1917; }
[data-skin="gunmetal"] { --bg-primary: #1c2026; }
[data-skin="phosphor"] { --bg-primary: #07120b; }
"#;

declare_plugin_contract!(
    plugin_name: "ReferenceStereoDriveFilter",
    engine_type: StereoDriveFilterEffect,
    html_source: REFERENCE_HTML,
    css_source: REFERENCE_CSS,
    controls: [
        DriveKnob => {
            param_index: 0,
            dom_id: "knob-drive",
            ipc_cmd: "ParamSetValue",
            proof: DspImpact::AmplifiesRms,
            stimulus: TestSignal::LinearChirp
        },
        CutoffKnob => {
            param_index: 1,
            dom_id: "knob-cutoff",
            ipc_cmd: "ParamSetValue",
            proof: DspImpact::AltersFrequencyResponse,
            stimulus: TestSignal::LinearChirp
        },
        MixKnob => {
            param_index: 2,
            dom_id: "knob-mix",
            ipc_cmd: "ParamSetValue",
            proof: DspImpact::MutatesWaveform,
            stimulus: TestSignal::LinearChirp
        },
        BypassButton => {
            param_index: 3,
            dom_id: "btn-bypass",
            ipc_cmd: "ParamSetValue",
            proof: DspImpact::PassThroughEqual,
            stimulus: TestSignal::LinearChirp
        }
    ],
    skins: [
        "minimal",
        "dark",
        "retro",
        "synth70",
        "gunmetal",
        "phosphor"
    ]
);

#[test]
fn core_exposes_atomic_meter_bridge_six_skins_editor_open_and_ui_prefs() {
    let bridge = base_plugin_core::AtomicMeterBridge::new();
    bridge.publish_dynamics_rt(0.5, 0.75, -3.0);
    assert_eq!(bridge.read_snapshot(), (0.5, 0.75, -3.0));

    assert_eq!(base_plugin_core::HardwareSkinId::ALL.len(), 6);
    for skin in base_plugin_core::HardwareSkinId::ALL {
        let pal = skin.palette();
        assert_ne!(pal.bg_primary, pal.accent_primary);
        assert_eq!(
            base_plugin_core::HardwareSkinId::from_id(skin.as_id()),
            Some(skin)
        );
    }

    let ctx = base_plugin_core::HostTransportContext::default();
    assert!(!ctx.editor_open);

    let tmp_dir = std::env::temp_dir().join("oas_v2_prefs_test");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let prefs_path = tmp_dir.join("ui_prefs.json");
    let _ = std::fs::remove_file(&prefs_path);

    let prefs = base_plugin_core::UiPreferences {
        skin: base_plugin_core::HardwareSkinId::Dark,
        width: 880,
        height: 580,
        compact_mode: false,
    };
    prefs.save_atomic(&prefs_path).expect("save prefs atomically");
    let loaded = base_plugin_core::UiPreferences::load_or_default(&prefs_path, 460, 540);
    assert_eq!(loaded, prefs);
    assert!(!tmp_dir.join("ui_prefs.tmp.json").exists());
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn bounded_custom_event_queue_and_drag_ready_state_roundtrip() {
    let queue = base_plugin_core::CustomEventQueue::new(4);
    for i in 0..6 {
        queue.push("evt", format!("{{\"n\":{i}}}"));
    }
    let drained = queue.drain_all();
    assert_eq!(drained.len(), 4);
    assert_eq!(drained[0].payload_json, "{\"n\":2}");
    assert_eq!(drained[3].payload_json, "{\"n\":5}");
    assert!(queue.drain_all().is_empty());

    let ready = base_plugin_core::DragReadyState::Ready {
        paths: vec!["sessions/130BPM_Fm/mix.wav".to_string()],
    };
    let raw = serde_json::to_string(&ready).expect("serialize DragReadyState");
    let back: base_plugin_core::DragReadyState =
        serde_json::from_str(&raw).expect("deserialize DragReadyState");
    assert_eq!(back, ready);
}

base_plugin_core::declare_native_plugin_contract!(
    test_name: test_native_reference_plugin_contract_certification,
    plugin_name: "NativeReferenceStereoDriveFilter",
    engine_type: StereoDriveFilterEffect,
    registered_control_ids: ["knob-drive", "knob-cutoff", "knob-mix", "btn-bypass"],
    controls: [
        DriveKnob => {
            param_index: 0,
            control_id: "knob-drive",
            proof: DspImpact::AmplifiesRms,
            stimulus: TestSignal::LinearChirp
        },
        CutoffKnob => {
            param_index: 1,
            control_id: "knob-cutoff",
            proof: DspImpact::AltersFrequencyResponse,
            stimulus: TestSignal::LinearChirp
        },
        MixKnob => {
            param_index: 2,
            control_id: "knob-mix",
            proof: DspImpact::MutatesWaveform,
            stimulus: TestSignal::LinearChirp
        },
        BypassButton => {
            param_index: 3,
            control_id: "btn-bypass",
            proof: DspImpact::PassThroughEqual,
            stimulus: TestSignal::LinearChirp
        }
    ],
    skins: [
        base_plugin_core::HardwareSkinId::Minimal,
        base_plugin_core::HardwareSkinId::Dark,
        base_plugin_core::HardwareSkinId::Retro,
        base_plugin_core::HardwareSkinId::Synth70,
        base_plugin_core::HardwareSkinId::Gunmetal,
        base_plugin_core::HardwareSkinId::Phosphor,
    ]
);
