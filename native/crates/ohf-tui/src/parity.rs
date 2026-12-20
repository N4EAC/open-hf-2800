//! Compiler-enforced GUI <-> TUI parity contract for `ohf-tui`.

use ohf_app::{FeatureSupport, FrontendParity, UiFeature};

/// Parity declaration for `ohf-tui`.
///
/// The `match` below MUST remain exhaustive (no `_ =>` wildcard) so any new
/// [`UiFeature`] added to `ohf-app` causes a compile error in `ohf-tui` until it
/// is wired up or explicitly justified as `GuiOnly`.
pub struct TuiParity;

impl FrontendParity for TuiParity {
    fn frontend_name() -> &'static str {
        "ohf-tui"
    }

    fn support_for(feature: UiFeature) -> FeatureSupport {
        match feature {
            UiFeature::ConnectAndLinkControl => {
                FeatureSupport::Supported("Tab 1 /connect <CALL> [GEAR], /disconnect, Tab 2 Enter on heard")
            }
            UiFeature::ChatAndDgrams => {
                FeatureSupport::Supported("Tab 1 interactive chat + Stream #1 / DGRAM badges")
            }
            UiFeature::FileTransfer => {
                FeatureSupport::Supported("Tab 1 /file <PATH>, /fileabort [tx|rx] + Stream #2 TX/RX progress bars")
            }
            UiFeature::RapidQsoAndAutoCq => {
                FeatureSupport::Supported("Tab 2 4-slot feed, /cq, /cqmsg, /autocq start|stop, hotkeys c/a/s")
            }
            UiFeature::HeardListAndSpots => {
                FeatureSupport::Supported("Tab 2 selectable Heard table (Enter=Connect, C=Clear)")
            }
            UiFeature::WinlinkTncMonitor => {
                FeatureSupport::Supported("Tab 4 Winlink/Pat & KISS live status + buffer bytes")
            }
            UiFeature::CatQsyAndBandPresets => {
                FeatureSupport::Supported("/qsy <freq|band|+kHz> + Tab 4 calling band presets")
            }
            UiFeature::RfSpectrumAndMeters => {
                FeatureSupport::Adapted("F2 compact 0-3.6 kHz sparkline spectrum + RX/TX dBFS meters")
            }
            UiFeature::IqConstellationPlot => {
                FeatureSupport::GuiOnly("Requires 2D GPU scatter plot; numeric EVM/SNR shown in status bar")
            }
            UiFeature::CoachingAndChannelHealth => {
                FeatureSupport::Supported("Header pills (TX DRIVE HOT / NARROW IF) + Tab 2 health card")
            }
            UiFeature::BeaconAndCwId => {
                FeatureSupport::Supported("/beacon, /id, F9 immediate CW ID")
            }
            UiFeature::PendingTxQueueControl => {
                FeatureSupport::Supported("Tab 4 pending/recent TX table (x=Cancel, X=Cancel All, /cancel)")
            }
            UiFeature::SetupAndRigConfig => {
                FeatureSupport::Supported("Tab 5 profile/rig/audio/BUSY editor (Enter=Edit, S=Save, R=Probe, T=PTT)")
            }
            UiFeature::AdifQsoLogging => {
                FeatureSupport::Supported("/log <CALL> ... and Tab 2 hotkey l (appends ADIF 3.1.4)")
            }
            UiFeature::QslCardVisualPreview => {
                FeatureSupport::GuiOnly("PNG card visual preview requires GUI; ADIF logging supported in TUI")
            }
            UiFeature::DiagnosticsBundleExport => {
                FeatureSupport::Supported("/diag [summary] and Tab 5 hotkey D (exports privacy-safe .zip)")
            }
            UiFeature::AutoUpdater => {
                FeatureSupport::Supported("/update, /update-install, Tab 5 hotkey U, header update banner")
            }
            UiFeature::SafetyHotkeysAbortHoldId => {
                FeatureSupport::Supported("Global F10/Ctrl+A Abort, F8/Ctrl+T TX Hold, F9 ID Now, Ctrl+Q Quit")
            }
            UiFeature::BandplanProfiles => {
                FeatureSupport::Supported("/profile [id|sync|import|duplicate|enforce], /narrow on|off, Tab 5 profile/enforce fields, header coaching badge")
            }
            UiFeature::RoundtableAndBulletins => {
                FeatureSupport::Supported("Tab 3 Roundtable/Bulletins, header NAV/CSMA badges, /join, /leave, /groups, /say, /relay, /bulletin")
            }
            UiFeature::CoordinatedCatQsy => {
                FeatureSupport::Supported("/qsy-peer, /qsy-accept, /qsy-decline, /qsy-cancel, header QSY badge, Tab 5 QSY auto-same-band & auto_bands whitelist")
            }
            UiFeature::PskReporterSpotting => {
                FeatureSupport::Supported("Tab 5 Setup opt-in PSKReporter Spotting toggle plus optional Antenna and Rig fields")
            }
            UiFeature::DeepSnrOhfd => {
                FeatureSupport::Supported("Tab 7 (OHFD) zoomed slow waterfall, TX tier/beacon controls, heard table + Tab 5 Setup + /ohfd command")
            }
            UiFeature::IgateFanout => {
                FeatureSupport::Supported("Tab 5 Setup opt-in APRS-IS iGate, SondeHub Amateur & PSKReporter OHFD fields + /igate command")
            }
            UiFeature::PerBandTxGain => {
                FeatureSupport::Supported("Tab 5 Setup TX Gain field and /tx-gain save the gain for the active band; applied automatically on band change")
            }
            UiFeature::OhfdTxDriveAndPower => FeatureSupport::Supported(
                "Tab 7 (OHFD) -/+ drive hotkeys, Drive / Payload Pwr status line, /ohfd backoff|drive|pwr",
            ),
            UiFeature::OhfdTxAbort => {
                FeatureSupport::Supported("Tab 7 (OHFD) [x] Stop TX hotkey, [TX ACTIVE] badge, /ohfd abort")
            }
            UiFeature::RigNominalPower => {
                FeatureSupport::Supported("Tab 5 Setup TX Power (dBm) field")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_app::verify_frontend_parity;

    #[test]
    fn tui_parity_contract_is_complete_and_only_excludes_visual_gui_features() {
        let (supported, adapted, gui_only) = verify_frontend_parity::<TuiParity>();
        assert_eq!(supported + adapted + gui_only, UiFeature::ALL.len());
        assert_eq!(gui_only, 2, "Only visual GPU/PNG features may be GuiOnly in ohf-tui");
        assert!(supported >= 17);
        assert_eq!(adapted, 1);
    }
}
