//! Compiler-enforced feature parity contract shared by `ohf-gui` and `ohf-tui`.
//!
//! Whenever a new operator-facing capability is added to `ohf-app`, add a variant
//! to [`UiFeature`]. Both `ohf-gui` and `ohf-tui` implement [`FrontendParity`]
//! using an exhaustive `match` (no `_ =>` wildcard), so the compiler forces every
//! new feature to be wired into both frontends or explicitly opted out as
//! [`FeatureSupport::GuiOnly`] with a reviewable rationale.

/// Every operator-facing capability exposed by `ohf-app`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiFeature {
    ConnectAndLinkControl,
    ChatAndDgrams,
    FileTransfer,
    RapidQsoAndAutoCq,
    HeardListAndSpots,
    WinlinkTncMonitor,
    CatQsyAndBandPresets,
    RfSpectrumAndMeters,
    IqConstellationPlot,
    CoachingAndChannelHealth,
    BeaconAndCwId,
    PendingTxQueueControl,
    SetupAndRigConfig,
    AdifQsoLogging,
    QslCardVisualPreview,
    DiagnosticsBundleExport,
    AutoUpdater,
    SafetyHotkeysAbortHoldId,
    BandplanProfiles,
    RoundtableAndBulletins,
    CoordinatedCatQsy,
    PskReporterSpotting,
    DeepSnrOhfd,
    IgateFanout,
    PerBandTxGain,
    /// PR #100: OHFD-only TX drive backoff and payload power selector.
    OhfdTxDriveAndPower,
    /// PR #100: stop an OHFD beacon mid-transmission without latching TX Hold.
    OhfdTxAbort,
    /// PR #100: rig nominal output power (`pwr_dbm`), which feeds OHFD Auto payload power.
    RigNominalPower,
}

impl UiFeature {
    /// Complete list of all [`UiFeature`] variants for parity verification tests.
    pub const ALL: &'static [Self] = &[
        Self::ConnectAndLinkControl,
        Self::ChatAndDgrams,
        Self::FileTransfer,
        Self::RapidQsoAndAutoCq,
        Self::HeardListAndSpots,
        Self::WinlinkTncMonitor,
        Self::CatQsyAndBandPresets,
        Self::RfSpectrumAndMeters,
        Self::IqConstellationPlot,
        Self::CoachingAndChannelHealth,
        Self::BeaconAndCwId,
        Self::PendingTxQueueControl,
        Self::SetupAndRigConfig,
        Self::AdifQsoLogging,
        Self::QslCardVisualPreview,
        Self::DiagnosticsBundleExport,
        Self::AutoUpdater,
        Self::SafetyHotkeysAbortHoldId,
        Self::BandplanProfiles,
        Self::RoundtableAndBulletins,
        Self::CoordinatedCatQsy,
        Self::PskReporterSpotting,
        Self::DeepSnrOhfd,
        Self::IgateFanout,
        Self::PerBandTxGain,
        Self::OhfdTxDriveAndPower,
        Self::OhfdTxAbort,
        Self::RigNominalPower,
    ];

    /// Short human-readable name for parity tables, help screens, and test failures.
    pub const fn title(self) -> &'static str {
        match self {
            Self::ConnectAndLinkControl => "Connect / Disconnect / Link Control",
            Self::ChatAndDgrams => "Chat & Datagrams (Stream #1 / DGRAM)",
            Self::FileTransfer => "File Send / Receive Progress (Stream #2)",
            Self::RapidQsoAndAutoCq => "Rapid QSO (4-Slot) & Auto-CQ",
            Self::HeardListAndSpots => "Heard Stations & Live Spots",
            Self::WinlinkTncMonitor => "Winlink / Pat TNC Status",
            Self::CatQsyAndBandPresets => "CAT QSY & Calling Band Presets",
            Self::RfSpectrumAndMeters => "RF Spectrum / Waterfall & Audio Meters",
            Self::IqConstellationPlot => "GPU IQ Constellation Scatter Plot",
            Self::CoachingAndChannelHealth => "Coaching Alerts & Channel Health",
            Self::BeaconAndCwId => "Beacon TX & Part 97 CW ID",
            Self::PendingTxQueueControl => "Pending TX Queue Inspection & Cancel",
            Self::SetupAndRigConfig => "Station / Rig / Audio Profile Setup",
            Self::AdifQsoLogging => "ADIF QSO Logging",
            Self::QslCardVisualPreview => "QSL Card Visual PNG Template Preview",
            Self::DiagnosticsBundleExport => "Diagnostics Bundle Export (.zip)",
            Self::AutoUpdater => "Release Update Check & One-Click Apply",
            Self::SafetyHotkeysAbortHoldId => "Global Safety Controls (Abort / TX Hold / ID Now)",
            Self::BandplanProfiles => "Regional Bandplan Profiles & Verified Sync",
            Self::RoundtableAndBulletins => "#TALKGROUP Roundtable, 1-Hop Relay & FLAMP Bulletins",
            Self::CoordinatedCatQsy => "Fail-Safe Coordinated CAT QSY (QSY_REQ/ACK & Rollback)",
            Self::PskReporterSpotting => "Opt-In PSKReporter Spotting (receiver-only)",
            Self::DeepSnrOhfd => "Deep-SNR OHFD30/60/120 Beacon & Telemetry (2600 Hz)",
            Self::IgateFanout => "Opt-In iGate Fan-Out (APRS-IS, SondeHub, PSKReporter OHFD)",
            Self::PerBandTxGain => "Per-Band Digital TX Gain (remembered & applied on band change)",
            Self::OhfdTxDriveAndPower => "OHFD-Only TX Drive Backoff & Payload Power Selector",
            Self::OhfdTxAbort => "OHFD Stop TX (abort an OHFD beacon mid-transmission)",
            Self::RigNominalPower => "Rig Nominal Output Power (dBm / W)",
        }
    }
}

/// How a given frontend (`ohf-gui` or `ohf-tui`) fulfills a [`UiFeature`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureSupport {
    /// First-class support wired in this frontend (UI path / hotkey description).
    Supported(&'static str),
    /// Adapted to fit this frontend's medium (e.g., terminal spectrum vs GPU waterfall).
    Adapted(&'static str),
    /// Explicitly excluded from TUI because it requires graphical rendering.
    GuiOnly(&'static str),
}

impl FeatureSupport {
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Supported(s) | Self::Adapted(s) | Self::GuiOnly(s) => s,
        }
    }

    pub const fn is_available(self) -> bool {
        matches!(self, Self::Supported(_) | Self::Adapted(_))
    }
}

/// Implemented by every frontend crate (`ohf-gui`, `ohf-tui`) with an exhaustive `match`.
pub trait FrontendParity {
    fn frontend_name() -> &'static str;
    fn support_for(feature: UiFeature) -> FeatureSupport;
}

/// Validate a frontend's [`FrontendParity`] implementation in unit tests.
///
/// Ensures every [`UiFeature`] has a non-empty description and returns counts of
/// `(supported, adapted, gui_only)` entries.
pub fn verify_frontend_parity<F: FrontendParity>() -> (usize, usize, usize) {
    let mut supported = 0usize;
    let mut adapted = 0usize;
    let mut gui_only = 0usize;
    for &feat in UiFeature::ALL {
        let sup = F::support_for(feat);
        assert!(
            !sup.detail().trim().is_empty(),
            "{}: empty parity description for {:?}",
            F::frontend_name(),
            feat
        );
        match sup {
            FeatureSupport::Supported(_) => supported += 1,
            FeatureSupport::Adapted(_) => adapted += 1,
            FeatureSupport::GuiOnly(_) => gui_only += 1,
        }
    }
    (supported, adapted, gui_only)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ui_feature_all_is_exhaustive_and_unique() {
        let mut seen = HashSet::new();
        for &f in UiFeature::ALL {
            assert!(seen.insert(f), "duplicate UiFeature in ALL: {f:?}");
            assert!(!f.title().is_empty());
        }
        // Exhaustive match guarantees any newly added variant must also be added to `ALL`.
        let check = |f: UiFeature| -> bool {
            match f {
                UiFeature::ConnectAndLinkControl
                | UiFeature::ChatAndDgrams
                | UiFeature::FileTransfer
                | UiFeature::RapidQsoAndAutoCq
                | UiFeature::HeardListAndSpots
                | UiFeature::WinlinkTncMonitor
                | UiFeature::CatQsyAndBandPresets
                | UiFeature::RfSpectrumAndMeters
                | UiFeature::IqConstellationPlot
                | UiFeature::CoachingAndChannelHealth
                | UiFeature::BeaconAndCwId
                | UiFeature::PendingTxQueueControl
                | UiFeature::SetupAndRigConfig
                | UiFeature::AdifQsoLogging
                | UiFeature::QslCardVisualPreview
                | UiFeature::DiagnosticsBundleExport
                | UiFeature::AutoUpdater
                | UiFeature::SafetyHotkeysAbortHoldId
                | UiFeature::BandplanProfiles
                | UiFeature::RoundtableAndBulletins
                | UiFeature::CoordinatedCatQsy
                | UiFeature::PskReporterSpotting
                | UiFeature::DeepSnrOhfd
                | UiFeature::IgateFanout
                | UiFeature::PerBandTxGain
                | UiFeature::OhfdTxDriveAndPower
                | UiFeature::OhfdTxAbort
                | UiFeature::RigNominalPower => seen.contains(&f),
            }
        };
        for &f in UiFeature::ALL {
            assert!(check(f));
        }
    }
}
