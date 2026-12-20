//! Cross-platform in-app release checker, SHA-256 verifier, and one-click updater.
//!
//! Uses the OS-provided `curl` (`%SystemRoot%\System32\curl.exe` on Windows 10/11,
//! `curl` on Linux/macOS) so TLS uses the native OS trust store with zero extra
//! Rust/TLS crates and full `+crt-static` compatibility.
//!
//! Supported one-click update flows (all gated by mandatory SHA-256 verification
//! against the release's `SHA256SUMS.txt` or per-platform `SHA256SUMS-*.txt`):
//! - Windows Installer (Inno Setup `/SILENT /relaunch=1`)
//! - Linux AppImage (atomic same-FS rename + relaunch)
//! - Linux Debian/Ubuntu/Raspberry Pi `.deb` (`pkexec apt-get install -y` + relaunch, with manual fallback)
//! - Linux Arch / Omarchy `.pkg.tar.zst` (`pkexec pacman -U --noconfirm` + relaunch, with manual fallback)
//! - Linux Portable `.tar.gz` (atomic per-file replacement in writable dir + relaunch, with manual fallback)
//! - macOS `.app` bundle (staged `.tar.gz` extract + post-exit atomic `.app` swap + `open -a` relaunch)

use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO: &str = "N4EAC/open-hf-2800";
pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/N4EAC/open-hf-2800/releases?per_page=15";
pub const GITHUB_RELEASES_PAGE: &str = "https://github.com/N4EAC/open-hf-2800/releases";
const ALLOWED_DOWNLOAD_PREFIX: &str = "https://github.com/N4EAC/open-hf-2800/releases/download/";
const ALLOWED_HTML_PREFIX: &str = "https://github.com/N4EAC/open-hf-2800/releases/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxPkgManager {
    ArchPacman,
    DebianDpkg,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    WindowsInstaller { install_dir: PathBuf },
    WindowsPortable { app_dir: PathBuf },
    LinuxAppImage { appimage_path: PathBuf, arch: String },
    LinuxDeb { arch: String },
    LinuxArchPkg { arch: String },
    LinuxTarball { app_dir: PathBuf, arch: String },
    MacOsAppBundle { app_bundle: PathBuf, arch: String },
    SourceOrUnknown,
}

impl InstallKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::WindowsInstaller { .. } => "Windows Installer (one-click update supported)",
            Self::WindowsPortable { .. } => "Windows Portable ZIP",
            Self::LinuxAppImage { .. } => "Linux AppImage (one-click update supported)",
            Self::LinuxDeb { .. } => "Linux Debian/Ubuntu .deb package (one-click update supported)",
            Self::LinuxArchPkg { .. } => "Arch / Omarchy package (one-click update supported)",
            Self::LinuxTarball { .. } => "Linux Portable Tarball (one-click update supported)",
            Self::MacOsAppBundle { .. } => "macOS App Bundle (one-click update supported)",
            Self::SourceOrUnknown => "Source / Development Build",
        }
    }

    pub fn action_button_label(&self) -> Option<&'static str> {
        match self {
            Self::WindowsInstaller { .. }
            | Self::LinuxAppImage { .. }
            | Self::LinuxDeb { .. }
            | Self::LinuxArchPkg { .. }
            | Self::LinuxTarball { .. }
            | Self::MacOsAppBundle { .. } => Some("Download & Install Update"),
            Self::WindowsPortable { .. } => Some("Download Verified Portable ZIP"),
            Self::SourceOrUnknown => None,
        }
    }

    pub fn supports_one_click_install(&self) -> bool {
        matches!(
            self,
            Self::WindowsInstaller { .. }
                | Self::LinuxAppImage { .. }
                | Self::LinuxDeb { .. }
                | Self::LinuxArchPkg { .. }
                | Self::LinuxTarball { .. }
                | Self::MacOsAppBundle { .. }
        )
    }

    /// Preferred per-platform checksum filename if unified `SHA256SUMS.txt` is absent.
    pub fn fallback_checksums_filename(&self) -> Option<&'static str> {
        match self {
            Self::WindowsInstaller { .. } | Self::WindowsPortable { .. } => {
                Some("SHA256SUMS-windows-x64.txt")
            }
            Self::LinuxAppImage { arch, .. }
            | Self::LinuxDeb { arch }
            | Self::LinuxTarball { arch, .. } => match arch.as_str() {
                "arm64" | "aarch64" => Some("SHA256SUMS-linux-arm64.txt"),
                _ => Some("SHA256SUMS-linux-x86_64.txt"),
            },
            Self::LinuxArchPkg { arch } => match arch_pkg_arch(arch) {
                "aarch64" => Some("SHA256SUMS-arch-aarch64.txt"),
                _ => Some("SHA256SUMS-arch-x86_64.txt"),
            },
            Self::MacOsAppBundle { arch, .. } => match deb_tar_arch(arch) {
                "arm64" => Some("SHA256SUMS-macos-arm64.txt"),
                _ => Some("SHA256SUMS-macos-x86_64.txt"),
            },
            Self::SourceOrUnknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    pub body: String,
    pub prerelease: bool,
    pub published_at: String,
    pub setup_exe_name: Option<String>,
    pub setup_exe_url: Option<String>,
    pub portable_zip_name: Option<String>,
    pub portable_zip_url: Option<String>,
    pub checksums_url: Option<String>,
    pub unified_checksums_url: Option<String>,
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseInfo {
    /// Return the checksum manifest URL for `kind`, preferring unified `SHA256SUMS.txt`
    /// and falling back to the platform-specific `SHA256SUMS-*.txt` file.
    pub fn checksums_url_for(&self, kind: &InstallKind) -> Option<&str> {
        if let Some(u) = self.unified_checksums_url.as_deref() {
            return Some(u);
        }
        if let Some(fname) = kind.fallback_checksums_filename() {
            if let Some(a) = self
                .assets
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(fname))
            {
                return Some(a.url.as_str());
            }
        }
        self.checksums_url.as_deref()
    }

    /// Select the release asset matching `kind`, if present on this GitHub Release.
    pub fn asset_for(&self, kind: &InstallKind) -> Option<ReleaseAsset> {
        match kind {
            InstallKind::WindowsInstaller { .. } => {
                if let (Some(name), Some(url)) = (&self.setup_exe_name, &self.setup_exe_url) {
                    return Some(ReleaseAsset {
                        name: name.clone(),
                        url: url.clone(),
                    });
                }
                self.find_asset_suffix("-windows-x64-setup.exe")
            }
            InstallKind::WindowsPortable { .. } => {
                if let (Some(name), Some(url)) = (&self.portable_zip_name, &self.portable_zip_url) {
                    return Some(ReleaseAsset {
                        name: name.clone(),
                        url: url.clone(),
                    });
                }
                self.find_asset_suffix("-windows-x64-portable.zip")
            }
            InstallKind::LinuxAppImage { arch, .. } => {
                let suffix = format!("-{}.appimage", arch.to_ascii_lowercase());
                self.find_asset_suffix(&suffix)
            }
            InstallKind::LinuxDeb { arch } => {
                let suffix = format!("-linux-{}.deb", deb_tar_arch(arch));
                self.find_asset_suffix(&suffix)
            }
            InstallKind::LinuxArchPkg { arch } => {
                let suffix = format!("-{}.pkg.tar.zst", arch_pkg_arch(arch));
                self.find_asset_suffix(&suffix)
            }
            InstallKind::LinuxTarball { arch, .. } => {
                let suffix = format!("-linux-{}.tar.gz", deb_tar_arch(arch));
                self.find_asset_suffix(&suffix)
            }
            InstallKind::MacOsAppBundle { arch, .. } => {
                let mac_arch = deb_tar_arch(arch);
                self.find_asset_suffix(&format!("-macos-{mac_arch}.tar.gz"))
                    .or_else(|| self.find_asset_suffix(&format!("-macos-{mac_arch}.dmg")))
            }
            InstallKind::SourceOrUnknown => None,
        }
    }

    fn find_asset_suffix(&self, suffix_lower: &str) -> Option<ReleaseAsset> {
        self.assets
            .iter()
            .find(|a| {
                let name = a.name.to_ascii_lowercase();
                // Ignore C ABI SDK archives even on older releases (e.g. v0.5.4-beta.1)
                // where `-sdk-` shared the same platform suffix as runtime tarballs.
                !name.contains("-sdk-") && !name.contains("-sdk.") && name.ends_with(suffix_lower)
            })
            .cloned()
    }
}

fn deb_tar_arch(arch: &str) -> &'static str {
    match arch {
        "aarch64" | "arm64" => "arm64",
        _ => "x86_64",
    }
}

fn arch_pkg_arch(arch: &str) -> &'static str {
    match arch {
        "aarch64" | "arm64" => "aarch64",
        _ => "x86_64",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current: String,
        latest_tag: Option<String>,
    },
    UpdateAvailable(Box<ReleaseInfo>),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        latest_tag: Option<String>,
    },
    Available(Box<ReleaseInfo>),
    Downloading {
        version: String,
        stage: String,
    },
    /// Verified package saved locally, with an optional copyable install command.
    ManualInstallReady {
        version: String,
        file_path: PathBuf,
        command_hint: Option<String>,
        guidance: String,
    },
    /// Update launched/applied and relaunching automatically.
    LaunchingInstaller {
        version: String,
        detail: String,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyUpdateResult {
    Relaunching { detail: String },
    ManualAction {
        file_path: PathBuf,
        command_hint: Option<String>,
        guidance: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Alpha(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Num(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Num(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// SemVer 2.0.0 version for comparing release tags (`0.4.0-beta.2 > 0.4.0-beta.1`, `0.4.0 > 0.4.0-beta.9`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreIdent>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw
            .trim()
            .strip_prefix('v')
            .or_else(|| raw.trim().strip_prefix('V'))
            .unwrap_or(raw.trim());
        let without_build = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre_str {
            Some(p) if !p.is_empty() => p
                .split('.')
                .filter(|s| !s.is_empty())
                .map(|tok| match tok.parse::<u64>() {
                    Ok(n) => PreIdent::Num(n),
                    Err(_) => PreIdent::Alpha(tok.to_ascii_lowercase()),
                })
                .collect(),
            _ => Vec::new(),
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater, // Stable > prerelease
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn default_include_prereleases() -> bool {
    CURRENT_VERSION.contains('-')
}

/// Detect how this binary was installed. The result is computed once per process and cached,
/// because on Linux it may spawn `pacman`/`dpkg-query`, and the UI asks for it every frame.
pub fn detect_install_kind() -> InstallKind {
    static CACHED: std::sync::OnceLock<InstallKind> = std::sync::OnceLock::new();
    CACHED.get_or_init(detect_install_kind_uncached).clone()
}

fn detect_install_kind_uncached() -> InstallKind {
    let exe = std::env::current_exe().ok();
    let appimage_env = std::env::var_os("APPIMAGE").map(PathBuf::from);
    let pkg_mgr = if cfg!(target_os = "linux") {
        exe.as_deref().and_then(probe_linux_pkg_owner)
    } else {
        None
    };
    detect_install_kind_detailed(
        exe.as_deref(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        appimage_env.as_deref(),
        pkg_mgr,
    )
}

/// Pure, unit-testable install-kind detector across Windows, Linux, and macOS.
pub fn detect_install_kind_detailed(
    current_exe: Option<&Path>,
    target_os: &str,
    target_arch: &str,
    appimage_env: Option<&Path>,
    linux_pkg_owner: Option<LinuxPkgManager>,
) -> InstallKind {
    match target_os {
        "windows" => {
            if let Some(dir) = current_exe.and_then(|p| p.parent()) {
                if dir.join("unins000.exe").is_file() {
                    return InstallKind::WindowsInstaller {
                        install_dir: dir.to_path_buf(),
                    };
                }
                return InstallKind::WindowsPortable {
                    app_dir: dir.to_path_buf(),
                };
            }
            InstallKind::SourceOrUnknown
        }
        "macos" => {
            if let Some(exe) = current_exe {
                if let Some(app_bundle) = find_enclosing_macos_app_bundle(exe) {
                    return InstallKind::MacOsAppBundle {
                        app_bundle,
                        arch: deb_tar_arch(target_arch).to_owned(),
                    };
                }
            }
            InstallKind::SourceOrUnknown
        }
        "linux" => {
            if let Some(appimage) = appimage_env {
                if !appimage.as_os_str().is_empty() && appimage.is_file() {
                    return InstallKind::LinuxAppImage {
                        appimage_path: appimage.to_path_buf(),
                        arch: arch_pkg_arch(target_arch).to_owned(),
                    };
                }
            }
            match linux_pkg_owner {
                Some(LinuxPkgManager::ArchPacman) => {
                    return InstallKind::LinuxArchPkg {
                        arch: arch_pkg_arch(target_arch).to_owned(),
                    };
                }
                Some(LinuxPkgManager::DebianDpkg) => {
                    return InstallKind::LinuxDeb {
                        arch: deb_tar_arch(target_arch).to_owned(),
                    };
                }
                None => {}
            }
            if let Some(dir) = current_exe.and_then(|p| p.parent()) {
                // Packaged Linux .tar.gz bundles place ohf-gui, ohf-modemd, and BUILD-VERSION.txt side-by-side.
                if dir.join("ohf-modemd").is_file() && dir.join("BUILD-VERSION.txt").is_file() {
                    return InstallKind::LinuxTarball {
                        app_dir: dir.to_path_buf(),
                        arch: deb_tar_arch(target_arch).to_owned(),
                    };
                }
            }
            InstallKind::SourceOrUnknown
        }
        _ => InstallKind::SourceOrUnknown,
    }
}

/// Legacy signature preserved for compatibility with existing callers/tests.
pub fn detect_install_kind_for(current_exe: Option<&Path>, is_windows: bool) -> InstallKind {
    detect_install_kind_detailed(
        current_exe,
        if is_windows { "windows" } else { "linux" },
        "x86_64",
        None,
        None,
    )
}

fn find_enclosing_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    // Expected layout: <anything>/open-hf-2800.app/Contents/MacOS/ohf-gui
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let ext = bundle_dir.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("app") {
        Some(bundle_dir.to_path_buf())
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_pkg_owner(exe: &Path) -> Option<LinuxPkgManager> {
    // Only probe package managers for binaries installed in system paths to avoid spawning
    // dpkg/pacman during cargo test or local dev builds.
    let s = exe.to_string_lossy();
    if !s.starts_with("/usr/") && !s.starts_with("/opt/") {
        return None;
    }
    if let Ok(out) = Command::new("pacman").args(["-Qo", &s]).output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if txt.contains("open-hf-2800") {
                return Some(LinuxPkgManager::ArchPacman);
            }
        }
    }
    if let Ok(out) = Command::new("dpkg-query").args(["-S", &s]).output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if txt.contains("open-hf-2800") {
                return Some(LinuxPkgManager::DebianDpkg);
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn probe_linux_pkg_owner(_exe: &Path) -> Option<LinuxPkgManager> {
    None
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn is_allowed_download_url(url: &str) -> bool {
    url.starts_with(ALLOWED_DOWNLOAD_PREFIX)
}

fn is_allowed_html_url(url: &str) -> bool {
    url.starts_with(ALLOWED_HTML_PREFIX)
}

/// Select the newest eligible GitHub release relative to `current_version`.
pub fn select_update_from_releases_json(
    json_bytes: &[u8],
    current_version: &str,
    include_prereleases: bool,
) -> Result<UpdateCheckOutcome, String> {
    let current = SemVer::parse(current_version)
        .ok_or_else(|| format!("invalid current version '{current_version}'"))?;
    let releases: Vec<GhRelease> = serde_json::from_slice(json_bytes)
        .map_err(|e| format!("failed to parse GitHub releases JSON: {e}"))?;

    let mut best: Option<(SemVer, ReleaseInfo)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Some(ver) = SemVer::parse(&rel.tag_name) else {
            continue;
        };
        let is_pre = rel.prerelease || ver.is_prerelease();
        if is_pre && !include_prereleases {
            continue;
        }

        let mut setup_exe_name = None;
        let mut setup_exe_url = None;
        let mut portable_zip_name = None;
        let mut portable_zip_url = None;
        let mut checksums_url = None;
        let mut unified_checksums_url = None;
        let mut assets = Vec::new();

        for a in rel.assets {
            if !is_allowed_download_url(&a.browser_download_url) {
                continue;
            }
            let lower = a.name.to_ascii_lowercase();
            if lower.ends_with("-windows-x64-setup.exe") {
                setup_exe_name = Some(a.name.clone());
                setup_exe_url = Some(a.browser_download_url.clone());
            } else if lower.ends_with("-windows-x64-portable.zip") {
                portable_zip_name = Some(a.name.clone());
                portable_zip_url = Some(a.browser_download_url.clone());
            } else if lower == "sha256sums.txt" {
                unified_checksums_url = Some(a.browser_download_url.clone());
            } else if lower == "sha256sums-windows-x64.txt" {
                checksums_url = Some(a.browser_download_url.clone());
            }
            assets.push(ReleaseAsset {
                name: a.name,
                url: a.browser_download_url,
            });
        }
        if checksums_url.is_none() {
            checksums_url = unified_checksums_url.clone();
        }

        let html_url = if is_allowed_html_url(&rel.html_url) {
            rel.html_url
        } else {
            GITHUB_RELEASES_PAGE.to_owned()
        };
        let version = rel.tag_name.trim_start_matches(['v', 'V']).to_owned();
        let info = ReleaseInfo {
            tag_name: rel.tag_name,
            version,
            html_url,
            body: rel.body.unwrap_or_default(),
            prerelease: is_pre,
            published_at: rel.published_at.unwrap_or_default(),
            setup_exe_name,
            setup_exe_url,
            portable_zip_name,
            portable_zip_url,
            checksums_url,
            unified_checksums_url,
            assets,
        };

        let is_newer = best.as_ref().map(|(b, _)| ver > *b).unwrap_or(true);
        if is_newer {
            best = Some((ver, info));
        }
    }

    match best {
        Some((ver, info)) if ver > current => Ok(UpdateCheckOutcome::UpdateAvailable(Box::new(info))),
        Some((_, info)) => Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_owned(),
            latest_tag: Some(info.tag_name),
        }),
        None => Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.to_owned(),
            latest_tag: None,
        }),
    }
}

/// Parse standard `SHA256SUMS` lines (`<64-hex>  <filename>`) and return the expected hex digest.
pub fn find_expected_sha256(checksums_text: &str, filename: &str) -> Option<String> {
    let target = filename.trim();
    for line in checksums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let name = name_raw.trim_start_matches('*');
        if name.eq_ignore_ascii_case(target)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let actual = compute_file_sha256(path)?;
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(format!(
            "SHA-256 verification failed for {}: expected {expected}, got {actual}",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        ));
    }
    Ok(())
}

fn find_curl_binary() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            let sys_curl = PathBuf::from(sys_root).join("System32").join("curl.exe");
            if sys_curl.is_file() {
                return sys_curl;
            }
        }
        PathBuf::from("curl.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("curl")
    }
}

#[cfg(windows)]
fn configure_hidden_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_hidden_command(_cmd: &mut Command) {}

fn curl_get_bytes(url: &str, timeout_sec: u32) -> Result<Vec<u8>, String> {
    curl_get_bytes_with_accept(url, timeout_sec, Some("application/vnd.github+json"))
}

pub(crate) fn curl_get_bytes_plain(url: &str, timeout_sec: u32) -> Result<Vec<u8>, String> {
    curl_get_bytes_with_accept(url, timeout_sec, None)
}

fn curl_get_bytes_with_accept(
    url: &str,
    timeout_sec: u32,
    accept: Option<&str>,
) -> Result<Vec<u8>, String> {
    let curl = find_curl_binary();
    let mut cmd = Command::new(&curl);
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--connect-timeout",
        "10",
        "--max-time",
        &timeout_sec.to_string(),
        "--max-filesize",
        "2097152",
    ]);
    if let Some(a) = accept {
        cmd.args(["-H", &format!("Accept: {a}")]);
    }
    cmd.args([
        "-H",
        &format!("User-Agent: open-hf-2800/{CURRENT_VERSION}"),
        url,
    ]);
    configure_hidden_command(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("HTTP request failed (exit {})", out.status)
        } else {
            format!("HTTP request failed: {stderr}")
        });
    }
    Ok(out.stdout)
}

fn curl_download_to_file(url: &str, dest: &Path, timeout_sec: u32) -> Result<(), String> {
    if !is_allowed_download_url(url) {
        return Err(format!("refusing to download from untrusted URL: {url}"));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create update directory: {e}"))?;
    }
    let part = dest.with_extension("part");
    let _ = fs::remove_file(&part);

    let curl = find_curl_binary();
    let mut cmd = Command::new(&curl);
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        &timeout_sec.to_string(),
        "-H",
        &format!("User-Agent: open-hf-2800/{CURRENT_VERSION}"),
        "-o",
    ]);
    cmd.arg(&part);
    cmd.arg(url);
    configure_hidden_command(&mut cmd);

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
    if !out.status.success() {
        let _ = fs::remove_file(&part);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("download failed (exit {})", out.status)
        } else {
            format!("download failed: {stderr}")
        });
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("failed to finalize download: {e}")
    })
}

/// Query GitHub Releases for a newer version of `open-hf-2800`.
pub fn check_latest_release(include_prereleases: bool) -> Result<UpdateCheckOutcome, String> {
    let body = curl_get_bytes(GITHUB_RELEASES_API, 20)?;
    select_update_from_releases_json(&body, CURRENT_VERSION, include_prereleases)
}

fn sanitize_version_dir(version: &str) -> String {
    let s: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if s.is_empty() {
        "latest".into()
    } else {
        s
    }
}

/// Download a release asset and verify its SHA-256 against the release's `SHA256SUMS.txt`
/// (or platform-specific `SHA256SUMS-*.txt`).
pub fn download_and_verify_release_asset_for(
    release: &ReleaseInfo,
    kind: &InstallKind,
    asset: &ReleaseAsset,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let checksums_url = release.checksums_url_for(kind).ok_or_else(|| {
        "Release is missing SHA256SUMS.txt; refusing unverified download.".to_owned()
    })?;
    if !is_allowed_download_url(checksums_url) {
        return Err("Refusing checksum download from untrusted URL.".into());
    }
    let checksums_bytes = curl_get_bytes(checksums_url, 30)?;
    let checksums_text = String::from_utf8_lossy(&checksums_bytes);
    let expected_sha = find_expected_sha256(&checksums_text, &asset.name)
        .ok_or_else(|| format!("Release SHA256SUMS does not list '{}'.", asset.name))?;

    let target_dir = dest_dir.join(sanitize_version_dir(&release.version));
    let dest_path = target_dir.join(&asset.name);

    // Reuse already-downloaded file only if its SHA-256 still matches.
    let already_valid = dest_path.is_file() && verify_file_sha256(&dest_path, &expected_sha).is_ok();
    if !already_valid {
        curl_download_to_file(&asset.url, &dest_path, 300)?;
        if let Err(e) = verify_file_sha256(&dest_path, &expected_sha) {
            let _ = fs::remove_file(&dest_path);
            return Err(e);
        }
    }
    Ok(dest_path)
}

/// Backward-compatible wrapper for Windows callers.
pub fn download_and_verify_release_asset(
    release: &ReleaseInfo,
    asset_name: &str,
    asset_url: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let kind = InstallKind::WindowsInstaller {
        install_dir: PathBuf::new(),
    };
    let asset = ReleaseAsset {
        name: asset_name.to_owned(),
        url: asset_url.to_owned(),
    };
    download_and_verify_release_asset_for(release, &kind, &asset, dest_dir)
}

/// Build the Inno Setup silent-upgrade arguments for an in-place Windows update.
/// `relaunch` adds `/relaunch=1`, which makes the installer start `ohf-gui.exe` when done.
pub fn build_inno_upgrade_args(install_dir: &Path, relaunch: bool) -> Vec<String> {
    let mut args = vec![
        "/SP-".into(),
        "/SILENT".into(),
        "/CLOSEAPPLICATIONS".into(),
        "/FORCECLOSEAPPLICATIONS".into(),
        "/NORESTART".into(),
        format!("/DIR={}", install_dir.display()),
    ];
    if relaunch {
        args.push("/relaunch=1".into());
    }
    args
}

/// Launch the verified Inno Setup installer so it upgrades in place and relaunches `ohf-gui.exe`.
#[cfg(windows)]
pub fn launch_windows_installer(
    installer_path: &Path,
    install_dir: &Path,
    relaunch: bool,
) -> Result<(), String> {
    let args = build_inno_upgrade_args(install_dir, relaunch);
    Command::new(installer_path)
        .args(&args)
        .spawn()
        .map_err(|e| format!("failed to launch installer {}: {e}", installer_path.display()))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn launch_windows_installer(
    _installer_path: &Path,
    _install_dir: &Path,
    _relaunch: bool,
) -> Result<(), String> {
    Err("In-place installer upgrade is only supported on Windows.".into())
}

/// Format a user-facing reason for a non-zero `pkexec` exit status.
///
/// Per `pkexec(1)`:
/// - `126`: the user dismissed the authentication dialog.
/// - `127`: authorization failed (commonly no polkit authentication agent running in the session).
pub fn describe_pkexec_failure(code: i32, stderr: &str) -> String {
    let trimmed = stderr.trim();
    match code {
        126 => "Administrator authorization was canceled.".to_owned(),
        127 => {
            if trimmed.is_empty() {
                "No polkit authentication agent is available (or authorization could not be completed)."
                    .to_owned()
            } else {
                format!("No polkit authentication agent / authorization unavailable ({trimmed}).")
            }
        }
        _ if trimmed.is_empty() => format!("Package installer exited with status {code}."),
        _ => format!("Package installer failed: {trimmed}"),
    }
}

/// Shell-quote a filesystem path for copyable manual fallback commands.
pub fn shell_quote_posix(path: &Path) -> String {
    let s = path.to_string_lossy();
    let escaped = s.replace('\'', "'\"'\"'");
    format!("'{escaped}'")
}

/// Build the `pkexec` command vector `(program, args)` and the manual `sudo` fallback command
/// for a Linux system package (`.deb` or Arch `.pkg.tar.zst`).
pub fn build_linux_pkg_install_commands(
    pkg_mgr: LinuxPkgManager,
    pkg_path: &Path,
) -> (Vec<String>, String) {
    let quoted = shell_quote_posix(pkg_path);
    match pkg_mgr {
        LinuxPkgManager::DebianDpkg => (
            vec![
                "apt-get".into(),
                "install".into(),
                "-y".into(),
                pkg_path.to_string_lossy().into_owned(),
            ],
            format!("sudo apt install -y {quoted}"),
        ),
        LinuxPkgManager::ArchPacman => (
            vec![
                "pacman".into(),
                "-U".into(),
                "--noconfirm".into(),
                pkg_path.to_string_lossy().into_owned(),
            ],
            format!("sudo pacman -U {quoted}"),
        ),
    }
}

/// Atomically replace a Linux AppImage on the same filesystem (`copy -> chmod +x -> rename`).
/// Does not spawn the new AppImage (kept pure so tests can verify the filesystem swap cleanly).
pub fn replace_appimage_in_place(verified_new: &Path, target_appimage: &Path) -> Result<(), String> {
    let parent = target_appimage
        .parent()
        .ok_or_else(|| format!("AppImage path '{}' has no parent directory", target_appimage.display()))?;
    let tmp_name = format!(
        ".ohf-update-{}-{}.AppImage.tmp",
        std::process::id(),
        target_appimage
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("open-hf-2800")
    );
    let staged = parent.join(tmp_name);
    let _ = fs::remove_file(&staged);
    fs::copy(verified_new, &staged).map_err(|e| {
        format!(
            "cannot write updated AppImage into {}: {e}",
            parent.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&staged);
            return Err(format!("failed to mark updated AppImage executable: {e}"));
        }
    }
    fs::rename(&staged, target_appimage).map_err(|e| {
        let _ = fs::remove_file(&staged);
        format!("failed to replace {}: {e}", target_appimage.display())
    })?;
    Ok(())
}

/// Replace every file in `app_dir` from an extracted Linux tarball root directory.
///
/// Two phases: every file is first copied to a sibling temp file, and only when all of them
/// staged cleanly are they renamed over their targets. A failure while staging (disk full,
/// permission denied) therefore leaves the install untouched instead of half-upgraded.
/// Renaming over running binaries never hits `ETXTBSY`.
pub fn replace_dir_tree_atomic(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    fn stage(
        src_dir: &Path,
        dst_dir: &Path,
        staged: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<(), String> {
        fs::create_dir_all(dst_dir)
            .map_err(|e| format!("failed to create {}: {e}", dst_dir.display()))?;
        let entries = fs::read_dir(src_dir)
            .map_err(|e| format!("failed to read {}: {e}", src_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
            let src_path = entry.path();
            let file_name = entry.file_name();
            let dst_path = dst_dir.join(&file_name);
            let meta = entry
                .metadata()
                .map_err(|e| format!("metadata error for {}: {e}", src_path.display()))?;
            if meta.is_dir() {
                stage(&src_path, &dst_path, staged)?;
            } else if meta.is_file() {
                let tmp_name = format!(
                    ".ohf-upd-{}-{}",
                    std::process::id(),
                    file_name.to_string_lossy()
                );
                let tmp_dst = dst_dir.join(tmp_name);
                let _ = fs::remove_file(&tmp_dst);
                fs::copy(&src_path, &tmp_dst)
                    .map_err(|e| format!("failed to stage {}: {e}", dst_path.display()))?;
                staged.push((tmp_dst.clone(), dst_path));
                #[cfg(unix)]
                {
                    let _ = fs::set_permissions(&tmp_dst, meta.permissions());
                }
            }
        }
        Ok(())
    }

    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    if let Err(e) = stage(src_root, dst_root, &mut staged) {
        for (tmp, _) in &staged {
            let _ = fs::remove_file(tmp);
        }
        return Err(format!("{e} (install left unchanged)"));
    }
    for (i, (tmp, dst)) in staged.iter().enumerate() {
        if let Err(e) = fs::rename(tmp, dst) {
            for (rest, _) in &staged[i..] {
                let _ = fs::remove_file(rest);
            }
            return Err(format!("failed to replace {}: {e}", dst.display()));
        }
    }
    Ok(())
}

/// Private per-user staging folder for downloaded updates.
///
/// On Unix this is `$XDG_CACHE_HOME/open-hf-2800/updates` (Linux, falling back to
/// `~/.cache`) or `~/Library/Caches/open-hf-2800/updates` (macOS), forced to mode 0700.
/// The shared `/tmp` is never used: another local user could replace a verified package
/// there before it is installed (as root, for `.deb`/Arch packages).
pub fn default_update_stage_root() -> Result<PathBuf, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is not set; cannot choose a private update folder.".to_owned())?;
        let cache_base = if cfg!(target_os = "macos") {
            home.join("Library").join("Caches")
        } else {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".cache"))
        };
        let app_dir = cache_base.join("open-hf-2800");
        let stage = app_dir.join("updates");
        fs::create_dir_all(&stage)
            .map_err(|e| format!("cannot create update folder {}: {e}", stage.display()))?;
        for dir in [&app_dir, &stage] {
            let meta = fs::symlink_metadata(dir)
                .map_err(|e| format!("cannot inspect {}: {e}", dir.display()))?;
            if !meta.is_dir() {
                return Err(format!(
                    "Update folder {} is not a plain directory; refusing to stage updates there.",
                    dir.display()
                ));
            }
            // chmod only succeeds for the owner, so this also rejects a folder someone else owns.
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                format!(
                    "Update folder {} is not owned by you ({e}); refusing to stage updates there.",
                    dir.display()
                )
            })?;
        }
        Ok(stage)
    }
    #[cfg(not(unix))]
    {
        // %TEMP% is already per-user on Windows.
        Ok(std::env::temp_dir().join("open-hf-2800-update"))
    }
}

/// Strip the ` (deleted)` suffix Linux appends to `/proc/self/exe` once the running binary
/// has been replaced on disk (e.g. by dpkg or pacman during an upgrade).
pub fn strip_deleted_exe_suffix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

/// POSIX shell helper that waits (up to 30 s) for the old GUI process to exit, then `exec`s
/// the updated binary. Arguments arrive as `$1` (pid) and `$2..` (program and its args).
pub const RELAUNCH_AFTER_EXIT_SCRIPT: &str = r#"
pid="$1"
shift
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 300 ]; do
    sleep 0.1
    i=$((i + 1))
done
exec "$@"
"#;

/// Relaunch `program` after this process exits when `relaunch` is set; otherwise do nothing.
#[cfg(target_os = "linux")]
fn maybe_relaunch_after_exit(relaunch: bool, program: &Path) -> Result<(), String> {
    if relaunch {
        spawn_relaunch_after_exit(program)
    } else {
        Ok(())
    }
}

/// User-facing detail for an applied update, depending on whether it relaunches.
#[cfg(target_os = "linux")]
fn applied_detail(relaunch: bool, done: &str) -> String {
    if relaunch {
        format!("{done} — relaunching automatically.")
    } else {
        format!("{done} — this program will close; start it again to use the new version.")
    }
}

/// Relaunch `program` once this process has exited, so the new instance never races the old
/// one for config saves or audio/serial/PTT devices.
#[cfg(target_os = "linux")]
fn spawn_relaunch_after_exit(program: &Path) -> Result<(), String> {
    Command::new("/bin/sh")
        .arg("-c")
        .arg(RELAUNCH_AFTER_EXIT_SCRIPT)
        .arg("ohf-relaunch")
        .arg(std::process::id().to_string())
        .arg(program)
        .args(forward_profile_args())
        .stdin(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to schedule relaunch of {}: {e}", program.display()))
}

#[cfg(unix)]
fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".ohf-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
fn has_graphical_pkexec() -> bool {
    let has_display = std::env::var_os("DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || std::env::var_os("WAYLAND_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
    if !has_display {
        return false;
    }
    Command::new("pkexec")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn extract_tar_gz(tar_path: &Path, dest_dir: &Path) -> Result<(), String> {
    if dest_dir.exists() {
        let _ = fs::remove_dir_all(dest_dir);
    }
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create staging directory: {e}"))?;
    let out = Command::new("tar")
        .arg("-xzf")
        .arg(tar_path)
        .arg("-C")
        .arg(dest_dir)
        .output()
        .map_err(|e| format!("failed to run tar: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!("tar extraction failed: {stderr}"));
    }
    Ok(())
}

/// Locate the extracted top-level bundle directory inside `extract_root` containing `marker_rel`.
pub fn find_extracted_bundle_root(extract_root: &Path, marker_rel: &Path) -> Option<PathBuf> {
    if extract_root.join(marker_rel).is_file() {
        return Some(extract_root.to_path_buf());
    }
    let entries = fs::read_dir(extract_root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join(marker_rel).is_file() {
            return Some(p);
        }
    }
    None
}

#[cfg(unix)]
fn forward_profile_args() -> Vec<String> {
    let mut out = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" || arg == "-p" {
            if let Some(val) = args.next() {
                out.push("--profile".into());
                out.push(val);
            }
        } else if arg.starts_with("--profile=") {
            out.push(arg);
        }
    }
    out
}

/// POSIX shell helper executed by macOS after `ohf-gui` exits to atomically swap `.app` bundles
/// and relaunch via `open -a`. All paths arrive safely as `$1..$4` (no shell interpolation);
/// any further arguments (e.g. `--profile <name>`) are passed to the relaunched app.
pub const MACOS_SWAP_HELPER_SCRIPT: &str = r#"
pid="$1"
staged_app="$2"
target_app="$3"
stage_root="$4"
shift 4
backup_app="${target_app}.ohf-update-bak"

# Wait up to 15 seconds for the running ohf-gui process to exit cleanly.
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 150 ]; do
    sleep 0.1
    i=$((i + 1))
done

rm -rf "$backup_app"
if [ -e "$target_app" ]; then
    mv "$target_app" "$backup_app" || exit 1
fi
if mv "$staged_app" "$target_app"; then
    rm -rf "$backup_app"
    rm -rf "$stage_root"
    xattr -dr com.apple.quarantine "$target_app" 2>/dev/null || true
    if [ -z "${OHF_UPDATER_SKIP_RELAUNCH:-}" ]; then
        if [ "$#" -gt 0 ]; then
            open -a "$target_app" --args "$@" >/dev/null 2>&1 || true
        else
            open -a "$target_app" >/dev/null 2>&1 || true
        fi
    fi
else
    if [ -e "$backup_app" ]; then
        mv "$backup_app" "$target_app" || true
    fi
    exit 1
fi
"#;

/// Apply a verified downloaded release package according to `install_kind`.
///
/// `before_replace` is invoked right before replacing running binaries or launching an
/// in-place installer so the caller can save config and cleanly stop/unkey `ohf-modemd`.
///
/// With `relaunch` false (terminal frontends such as `ohf-tui`, which a detached helper cannot
/// bring back into the user's terminal), the update is applied the same way but nothing is
/// restarted; the returned detail tells the user to start the program again.
pub fn apply_verified_update<F>(
    install_kind: &InstallKind,
    version: &str,
    verified_file: &Path,
    stage_root: &Path,
    relaunch: bool,
    mut before_replace: F,
) -> Result<ApplyUpdateResult, String>
where
    F: FnMut(),
{
    match install_kind {
        InstallKind::WindowsInstaller { install_dir } => {
            before_replace();
            launch_windows_installer(verified_file, install_dir, relaunch)?;
            Ok(ApplyUpdateResult::Relaunching {
                detail: if relaunch {
                    format!(
                        "SHA-256 verified! Launching v{version} installer — open-hf-2800 will close and relaunch automatically."
                    )
                } else {
                    format!(
                        "SHA-256 verified! Launching v{version} installer — this program will close; start it again once the installer finishes."
                    )
                },
            })
        }
        InstallKind::WindowsPortable { .. } => Ok(ApplyUpdateResult::ManualAction {
            file_path: verified_file.to_path_buf(),
            command_hint: None,
            guidance: "Close open-hf-2800 and extract the verified ZIP to replace your portable folder.".into(),
        }),
        InstallKind::LinuxAppImage { appimage_path, .. } => {
            #[cfg(target_os = "linux")]
            {
                let parent_writable = appimage_path.parent().map(is_dir_writable).unwrap_or(false);
                if !parent_writable {
                    let cmd = format!(
                        "sudo install -m 755 {} {}",
                        shell_quote_posix(verified_file),
                        shell_quote_posix(appimage_path)
                    );
                    return Ok(ApplyUpdateResult::ManualAction {
                        file_path: verified_file.to_path_buf(),
                        command_hint: Some(cmd),
                        guidance: format!(
                            "The AppImage folder ({}) is not writable by your user. Run the command below to install v{version}:",
                            appimage_path.parent().map(|p| p.display().to_string()).unwrap_or_default()
                        ),
                    });
                }
                before_replace();
                replace_appimage_in_place(verified_file, appimage_path)?;
                maybe_relaunch_after_exit(relaunch, appimage_path).map_err(|e| {
                    format!("Updated AppImage in place, but {e}. Start it again manually.")
                })?;
                Ok(ApplyUpdateResult::Relaunching {
                    detail: applied_detail(
                        relaunch,
                        &format!("SHA-256 verified! AppImage updated to v{version}"),
                    ),
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (appimage_path, &mut before_replace);
                Err("Linux AppImage updates are only supported on Linux.".into())
            }
        }
        InstallKind::LinuxDeb { .. } | InstallKind::LinuxArchPkg { .. } => {
            let pkg_mgr = if matches!(install_kind, InstallKind::LinuxArchPkg { .. }) {
                LinuxPkgManager::ArchPacman
            } else {
                LinuxPkgManager::DebianDpkg
            };
            let (pkexec_args, manual_cmd) = build_linux_pkg_install_commands(pkg_mgr, verified_file);
            #[cfg(target_os = "linux")]
            {
                if !has_graphical_pkexec() {
                    return Ok(ApplyUpdateResult::ManualAction {
                        file_path: verified_file.to_path_buf(),
                        command_hint: Some(manual_cmd),
                        guidance: format!(
                            "SHA-256 verified! No graphical polkit prompt (pkexec) detected — run the command below in a terminal to install v{version}:"
                        ),
                    });
                }
                // Resolve the relaunch path before the package manager replaces the binary:
                // afterwards /proc/self/exe reads "/usr/bin/ohf-gui (deleted)".
                let relaunch_bin = std::env::current_exe()
                    .map(strip_deleted_exe_suffix)
                    .unwrap_or_else(|_| PathBuf::from("/usr/bin/ohf-gui"));
                before_replace();
                let out = Command::new("pkexec")
                    .args(&pkexec_args)
                    .output()
                    .map_err(|e| format!("failed to launch pkexec: {e}"))?;
                if out.status.success() {
                    if let Err(e) = maybe_relaunch_after_exit(relaunch, &relaunch_bin) {
                        return Err(format!(
                            "Package upgraded to v{version}, but {e}. Start open-hf-2800 again manually."
                        ));
                    }
                    return Ok(ApplyUpdateResult::Relaunching {
                        detail: applied_detail(
                            relaunch,
                            &format!("Package upgraded to v{version}"),
                        ),
                    });
                }
                let code = out.status.code().unwrap_or(-1);
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                let why = describe_pkexec_failure(code, &stderr);
                Ok(ApplyUpdateResult::ManualAction {
                    file_path: verified_file.to_path_buf(),
                    command_hint: Some(manual_cmd),
                    guidance: format!(
                        "{why} The verified v{version} package is already downloaded — you can finish installing in a terminal:"
                    ),
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (pkexec_args, &mut before_replace);
                Ok(ApplyUpdateResult::ManualAction {
                    file_path: verified_file.to_path_buf(),
                    command_hint: Some(manual_cmd),
                    guidance: format!("Verified package for v{version} saved locally."),
                })
            }
        }
        InstallKind::LinuxTarball { app_dir, .. } => {
            #[cfg(target_os = "linux")]
            {
                if !is_dir_writable(app_dir) {
                    let cmd = format!(
                        "sudo tar -xzf {} -C {} --strip-components=1",
                        shell_quote_posix(verified_file),
                        shell_quote_posix(app_dir)
                    );
                    return Ok(ApplyUpdateResult::ManualAction {
                        file_path: verified_file.to_path_buf(),
                        command_hint: Some(cmd),
                        guidance: format!(
                            "Install folder {} is not writable by your user. Run the command below to upgrade to v{version}:",
                            app_dir.display()
                        ),
                    });
                }
                let extract_dir = stage_root.join(format!("extract-{}", std::process::id()));
                extract_tar_gz(verified_file, &extract_dir)?;
                let Some(bundle_root) =
                    find_extracted_bundle_root(&extract_dir, Path::new("ohf-gui"))
                else {
                    let _ = fs::remove_dir_all(&extract_dir);
                    return Err("Downloaded Linux tarball is missing the ohf-gui binary.".into());
                };
                before_replace();
                let replace_res = replace_dir_tree_atomic(&bundle_root, app_dir);
                let _ = fs::remove_dir_all(&extract_dir);
                replace_res?;
                maybe_relaunch_after_exit(relaunch, &app_dir.join("ohf-gui")).map_err(|e| {
                    format!("Updated binaries in place, but {e}. Start ohf-gui again manually.")
                })?;
                Ok(ApplyUpdateResult::Relaunching {
                    detail: applied_detail(
                        relaunch,
                        &format!("SHA-256 verified! Updated to v{version}"),
                    ),
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (app_dir, stage_root, &mut before_replace);
                Err("Linux tarball updates are only supported on Linux.".into())
            }
        }
        InstallKind::MacOsAppBundle { app_bundle, .. } => {
            #[cfg(target_os = "macos")]
            {
                let is_tar_gz = verified_file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_ascii_lowercase().ends_with(".tar.gz"))
                    .unwrap_or(false);
                let parent_writable = app_bundle.parent().map(is_dir_writable).unwrap_or(false);
                if !is_tar_gz || !parent_writable {
                    let guidance = if !is_tar_gz {
                        format!("SHA-256 verified! Open the downloaded DMG and drag open-hf-2800.app to Applications to finish updating to v{version}.")
                    } else {
                        format!(
                            "SHA-256 verified! Folder {} requires administrator permissions to replace open-hf-2800.app. Extract the archive or run the command below:",
                            app_bundle.parent().map(|p| p.display().to_string()).unwrap_or_default()
                        )
                    };
                    let cmd = if is_tar_gz {
                        app_bundle.parent().map(|p| {
                            format!(
                                "sudo tar -xzf {} -C {}",
                                shell_quote_posix(verified_file),
                                shell_quote_posix(p)
                            )
                        })
                    } else {
                        None
                    };
                    return Ok(ApplyUpdateResult::ManualAction {
                        file_path: verified_file.to_path_buf(),
                        command_hint: cmd,
                        guidance,
                    });
                }
                let extract_dir = stage_root.join(format!("macos-stage-{}", std::process::id()));
                extract_tar_gz(verified_file, &extract_dir)?;
                let Some(staged_app) = find_extracted_bundle_root(
                    &extract_dir,
                    Path::new("Contents/MacOS/ohf-gui"),
                ) else {
                    let _ = fs::remove_dir_all(&extract_dir);
                    return Err(
                        "Downloaded macOS archive is missing open-hf-2800.app/Contents/MacOS/ohf-gui."
                            .into(),
                    );
                };
                before_replace();
                let mut helper = Command::new("/bin/sh");
                if !relaunch {
                    helper.env("OHF_UPDATER_SKIP_RELAUNCH", "1");
                }
                helper
                    .arg("-c")
                    .arg(MACOS_SWAP_HELPER_SCRIPT)
                    .arg("ohf-macos-updater")
                    .arg(std::process::id().to_string())
                    .arg(&staged_app)
                    .arg(app_bundle)
                    .arg(&extract_dir)
                    .args(forward_profile_args())
                    .spawn()
                    .map_err(|e| format!("failed to launch macOS bundle updater helper: {e}"))?;
                Ok(ApplyUpdateResult::Relaunching {
                    detail: if relaunch {
                        format!(
                            "SHA-256 verified! Swapping app bundle to v{version} — open-hf-2800 will close and relaunch automatically."
                        )
                    } else {
                        format!(
                            "SHA-256 verified! Swapping app bundle to v{version} — this program will close; start it again to use the new version."
                        )
                    },
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (app_bundle, stage_root, relaunch, &mut before_replace);
                Err("macOS bundle updates are only supported on macOS.".into())
            }
        }
        InstallKind::SourceOrUnknown => Err(
            "Running from a source/development build — download a release package or pull git main to update."
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_V05_RELEASES_JSON: &[u8] = br#"[
      {
        "tag_name": "v0.5.1-beta.1",
        "html_url": "https://github.com/N4EAC/open-hf-2800/releases/tag/v0.5.1-beta.1",
        "body": "Cross-platform one-click auto-updater",
        "draft": false,
        "prerelease": true,
        "published_at": "2026-12-13T00:00:00Z",
        "assets": [
          {
            "name": "open-hf-2800-0.5.1-beta.1-windows-x64-setup.exe",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-windows-x64-setup.exe"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-windows-x64-portable.zip",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-windows-x64-portable.zip"
          },
          {
            "name": "Open-HF-2800-0.5.1-beta.1-x86_64.AppImage",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/Open-HF-2800-0.5.1-beta.1-x86_64.AppImage"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-linux-x86_64.deb",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-linux-x86_64.deb"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-linux-x86_64.tar.gz",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-linux-x86_64.tar.gz"
          },
          {
            "name": "open-hf-2800-0.5.1beta1-1-x86_64.pkg.tar.zst",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1beta1-1-x86_64.pkg.tar.zst"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-linux-arm64.deb",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-linux-arm64.deb"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-linux-arm64.tar.gz",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-linux-arm64.tar.gz"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-macos-arm64.tar.gz",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-macos-arm64.tar.gz"
          },
          {
            "name": "open-hf-2800-0.5.1-beta.1-macos-arm64.dmg",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/open-hf-2800-0.5.1-beta.1-macos-arm64.dmg"
          },
          {
            "name": "SHA256SUMS.txt",
            "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.1-beta.1/SHA256SUMS.txt"
          }
        ]
      }
    ]"#;

    #[test]
    fn semver_ordering_handles_betas_rcs_and_stable() {
        let b1 = SemVer::parse("v0.4.0-beta.1").unwrap();
        let b2 = SemVer::parse("0.4.0-beta.2").unwrap();
        let b10 = SemVer::parse("0.4.0-beta.10").unwrap();
        let rc1 = SemVer::parse("0.4.0-rc.1").unwrap();
        let rel = SemVer::parse("0.4.0").unwrap();
        let patch = SemVer::parse("v0.4.1").unwrap();

        assert!(b2 > b1);
        assert!(b10 > b2);
        assert!(rc1 > b10);
        assert!(rel > rc1);
        assert!(patch > rel);
        assert!(b1.is_prerelease());
        assert!(!rel.is_prerelease());
    }

    #[test]
    fn selects_latest_eligible_release_and_respects_prerelease_flag() {
        let sample = br#"[
          {
            "tag_name": "v0.4.0-beta.2",
            "html_url": "https://github.com/N4EAC/open-hf-2800/releases/tag/v0.4.0-beta.2",
            "body": "Bug fixes for 40m CQ calling",
            "draft": false,
            "prerelease": true,
            "published_at": "2026-12-09T00:00:00Z",
            "assets": [
              {
                "name": "open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe",
                "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.4.0-beta.2/open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe"
              },
              {
                "name": "open-hf-2800-0.4.0-beta.2-windows-x64-portable.zip",
                "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.4.0-beta.2/open-hf-2800-0.4.0-beta.2-windows-x64-portable.zip"
              },
              {
                "name": "SHA256SUMS-windows-x64.txt",
                "browser_download_url": "https://github.com/N4EAC/open-hf-2800/releases/download/v0.4.0-beta.2/SHA256SUMS-windows-x64.txt"
              }
            ]
          },
          {
            "tag_name": "v0.3.2",
            "html_url": "https://github.com/N4EAC/open-hf-2800/releases/tag/v0.3.2",
            "body": "Older release",
            "draft": false,
            "prerelease": false,
            "assets": []
          },
          {
            "tag_name": "preview-0.5.0-beta.1",
            "html_url": "https://github.com/N4EAC/open-hf-2800/releases/tag/preview-0.5.0-beta.1",
            "body": "Manual preview build ignored by auto-updater",
            "draft": false,
            "prerelease": true,
            "assets": []
          },
          {
            "tag_name": "v9.9.9",
            "html_url": "https://github.com/N4EAC/open-hf-2800/releases/tag/v9.9.9",
            "draft": true,
            "prerelease": false,
            "assets": []
          }
        ]"#;

        assert!(SemVer::parse("preview-0.5.0-beta.1").is_none());
        let res = select_update_from_releases_json(sample, "0.4.0-beta.1", true).unwrap();
        match res {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert_eq!(info.version, "0.4.0-beta.2");
                assert_eq!(
                    info.setup_exe_name.as_deref(),
                    Some("open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe")
                );
                assert!(info.checksums_url.is_some());
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        let stable_only = select_update_from_releases_json(sample, "0.4.0-beta.1", false).unwrap();
        assert!(matches!(stable_only, UpdateCheckOutcome::UpToDate { .. }));
    }

    #[test]
    fn selects_exact_assets_and_unified_checksums_across_all_5_platforms() {
        let UpdateCheckOutcome::UpdateAvailable(info) =
            select_update_from_releases_json(SAMPLE_V05_RELEASES_JSON, "0.5.0-beta.3", true)
                .unwrap()
        else {
            panic!("expected UpdateAvailable");
        };

        let cases = [
            (
                InstallKind::WindowsInstaller {
                    install_dir: PathBuf::from("C:\\open-hf-2800"),
                },
                "open-hf-2800-0.5.1-beta.1-windows-x64-setup.exe",
            ),
            (
                InstallKind::WindowsPortable {
                    app_dir: PathBuf::from("C:\\portable"),
                },
                "open-hf-2800-0.5.1-beta.1-windows-x64-portable.zip",
            ),
            (
                InstallKind::LinuxAppImage {
                    appimage_path: PathBuf::from("/home/u/Open-HF-2800.AppImage"),
                    arch: "x86_64".into(),
                },
                "Open-HF-2800-0.5.1-beta.1-x86_64.AppImage",
            ),
            (
                InstallKind::LinuxDeb {
                    arch: "x86_64".into(),
                },
                "open-hf-2800-0.5.1-beta.1-linux-x86_64.deb",
            ),
            (
                InstallKind::LinuxDeb {
                    arch: "arm64".into(),
                },
                "open-hf-2800-0.5.1-beta.1-linux-arm64.deb",
            ),
            (
                InstallKind::LinuxArchPkg {
                    arch: "x86_64".into(),
                },
                "open-hf-2800-0.5.1beta1-1-x86_64.pkg.tar.zst",
            ),
            (
                InstallKind::LinuxTarball {
                    app_dir: PathBuf::from("/opt/open-hf"),
                    arch: "x86_64".into(),
                },
                "open-hf-2800-0.5.1-beta.1-linux-x86_64.tar.gz",
            ),
            (
                InstallKind::LinuxTarball {
                    app_dir: PathBuf::from("/home/pi/open-hf"),
                    arch: "arm64".into(),
                },
                "open-hf-2800-0.5.1-beta.1-linux-arm64.tar.gz",
            ),
            (
                InstallKind::MacOsAppBundle {
                    app_bundle: PathBuf::from("/Applications/open-hf-2800.app"),
                    arch: "arm64".into(),
                },
                "open-hf-2800-0.5.1-beta.1-macos-arm64.tar.gz",
            ),
        ];

        for (kind, expected_name) in cases {
            let asset = info
                .asset_for(&kind)
                .unwrap_or_else(|| panic!("missing asset for {kind:?}"));
            assert_eq!(asset.name, expected_name);
            assert!(
                info.checksums_url_for(&kind)
                    .unwrap_or("")
                    .ends_with("/SHA256SUMS.txt"),
                "expected unified SHA256SUMS.txt for {kind:?}"
            );
        }
        assert!(info.asset_for(&InstallKind::SourceOrUnknown).is_none());
    }

    #[test]
    fn asset_for_never_selects_sdk_archives_even_when_listed_first() {
        let mk = |name: &str| ReleaseAsset {
            name: name.into(),
            url: format!("https://github.com/N4EAC/open-hf-2800/releases/download/v0.5.4-beta.1/{name}"),
        };
        let info = ReleaseInfo {
            tag_name: "v0.5.4-beta.1".into(),
            version: "0.5.4-beta.1".into(),
            html_url: GITHUB_RELEASES_PAGE.into(),
            body: String::new(),
            prerelease: true,
            published_at: String::new(),
            setup_exe_name: None,
            setup_exe_url: None,
            portable_zip_name: None,
            portable_zip_url: None,
            checksums_url: None,
            unified_checksums_url: None,
            assets: vec![
                // Legacy v0.5.4-beta.1 SDK names listed before runtime tarballs.
                mk("open-hf-2800-0.5.4-beta.1-sdk-linux-x86_64.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-sdk-linux-arm64.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-sdk-macos-arm64.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-sdk-windows-x64.zip"),
                // New `-sdk` suffix names listed before runtime tarballs.
                mk("open-hf-2800-0.5.4-beta.1-linux-x86_64-sdk.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-linux-arm64-sdk.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-macos-arm64-sdk.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-windows-x64-sdk.zip"),
                // Runtime archives.
                mk("open-hf-2800-0.5.4-beta.1-linux-x86_64.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-linux-arm64.tar.gz"),
                mk("open-hf-2800-0.5.4-beta.1-macos-arm64.tar.gz"),
            ],
        };

        assert_eq!(
            info.asset_for(&InstallKind::LinuxTarball {
                app_dir: PathBuf::from("/opt/open-hf"),
                arch: "x86_64".into(),
            })
            .unwrap()
            .name,
            "open-hf-2800-0.5.4-beta.1-linux-x86_64.tar.gz"
        );
        assert_eq!(
            info.asset_for(&InstallKind::LinuxTarball {
                app_dir: PathBuf::from("/home/pi/open-hf"),
                arch: "arm64".into(),
            })
            .unwrap()
            .name,
            "open-hf-2800-0.5.4-beta.1-linux-arm64.tar.gz"
        );
        assert_eq!(
            info.asset_for(&InstallKind::MacOsAppBundle {
                app_bundle: PathBuf::from("/Applications/open-hf-2800.app"),
                arch: "arm64".into(),
            })
            .unwrap()
            .name,
            "open-hf-2800-0.5.4-beta.1-macos-arm64.tar.gz"
        );
        assert!(
            info.asset_for(&InstallKind::WindowsPortable {
                app_dir: PathBuf::from("C:\\open-hf"),
            })
            .is_none()
        );
    }

    #[test]
    fn fork_updater_rejects_upstream_assets() {
        let upstream = String::from_utf8(SAMPLE_V05_RELEASES_JSON.to_vec()).unwrap()
            .replace("N4EAC/open-hf-2800", "NT7S/open-hf-2800");
        let outcome = select_update_from_releases_json(upstream.as_bytes(), "0.4.0", true).unwrap();
        match outcome {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert!(info.assets.is_empty());
                assert!(info.setup_exe_url.is_none());
                assert_eq!(info.html_url, GITHUB_RELEASES_PAGE);
            }
            other => panic!("expected filtered release, got {other:?}"),
        }
    }

    #[test]
    fn rejects_untrusted_download_urls() {
        let sample = br#"[{
            "tag_name": "v0.5.0",
            "html_url": "https://evil.example/release",
            "draft": false,
            "prerelease": false,
            "assets": [
              {
                "name": "open-hf-2800-0.5.0-windows-x64-setup.exe",
                "browser_download_url": "https://evil.example/malware.exe"
              },
              {
                "name": "Open-HF-2800-0.5.0-x86_64.AppImage",
                "browser_download_url": "http://github.com/N4EAC/open-hf-2800/releases/download/v0.5.0/Open-HF-2800-0.5.0-x86_64.AppImage"
              }
            ]
        }]"#;
        let res = select_update_from_releases_json(sample, "0.4.0-beta.1", false).unwrap();
        match res {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert!(info.setup_exe_url.is_none());
                assert!(info.assets.is_empty());
                assert_eq!(info.html_url, GITHUB_RELEASES_PAGE);
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }
    }

    #[test]
    fn parses_and_verifies_sha256sums() {
        let tmp = std::env::temp_dir().join("ohf_updater_sha_test.bin");
        fs::write(&tmp, b"open-hf-2800-test-payload").unwrap();
        let actual = compute_file_sha256(&tmp).unwrap();
        let sums = format!(
            "{actual}  open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe\n\
             0000000000000000000000000000000000000000000000000000000000000000  other.zip\n"
        );
        let found =
            find_expected_sha256(&sums, "open-hf-2800-0.4.0-beta.2-windows-x64-setup.exe").unwrap();
        assert_eq!(found, actual);
        assert!(verify_file_sha256(&tmp, &found).is_ok());
        assert!(verify_file_sha256(
            &tmp,
            "1111111111111111111111111111111111111111111111111111111111111111"
        )
        .is_err());
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn detects_all_platform_install_kinds() {
        let root = std::env::temp_dir().join(format!("ohf_updater_kind_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Windows portable vs installer
        let win_exe = root.join("ohf-gui.exe");
        fs::write(&win_exe, b"").unwrap();
        assert_eq!(
            detect_install_kind_for(Some(&win_exe), false),
            InstallKind::SourceOrUnknown
        );
        assert_eq!(
            detect_install_kind_for(Some(&win_exe), true),
            InstallKind::WindowsPortable {
                app_dir: root.clone()
            }
        );
        fs::write(root.join("unins000.exe"), b"").unwrap();
        assert_eq!(
            detect_install_kind_for(Some(&win_exe), true),
            InstallKind::WindowsInstaller {
                install_dir: root.clone()
            }
        );

        // Linux AppImage
        let appimg = root.join("Open-HF-2800-0.5.0-beta.3-x86_64.AppImage");
        fs::write(&appimg, b"fake-appimage").unwrap();
        assert_eq!(
            detect_install_kind_detailed(
                Some(Path::new("/tmp/.mount_ohf/usr/bin/ohf-gui")),
                "linux",
                "x86_64",
                Some(&appimg),
                None,
            ),
            InstallKind::LinuxAppImage {
                appimage_path: appimg.clone(),
                arch: "x86_64".into(),
            }
        );

        // Linux Arch & Debian system packages
        assert_eq!(
            detect_install_kind_detailed(
                Some(Path::new("/usr/bin/ohf-gui")),
                "linux",
                "x86_64",
                None,
                Some(LinuxPkgManager::ArchPacman),
            ),
            InstallKind::LinuxArchPkg {
                arch: "x86_64".into()
            }
        );
        assert_eq!(
            detect_install_kind_detailed(
                Some(Path::new("/usr/bin/ohf-gui")),
                "linux",
                "aarch64",
                None,
                Some(LinuxPkgManager::DebianDpkg),
            ),
            InstallKind::LinuxDeb {
                arch: "arm64".into()
            }
        );

        // Linux portable tarball (sibling ohf-modemd + BUILD-VERSION.txt)
        let tar_dir = root.join("tarball");
        fs::create_dir_all(&tar_dir).unwrap();
        let tar_gui = tar_dir.join("ohf-gui");
        fs::write(&tar_gui, b"").unwrap();
        fs::write(tar_dir.join("ohf-modemd"), b"").unwrap();
        fs::write(tar_dir.join("BUILD-VERSION.txt"), b"0.5.0-beta.3\n").unwrap();
        assert_eq!(
            detect_install_kind_detailed(Some(&tar_gui), "linux", "x86_64", None, None),
            InstallKind::LinuxTarball {
                app_dir: tar_dir.clone(),
                arch: "x86_64".into(),
            }
        );

        // macOS .app bundle
        let mac_exe = Path::new("/Applications/open-hf-2800.app/Contents/MacOS/ohf-gui");
        assert_eq!(
            detect_install_kind_detailed(Some(mac_exe), "macos", "aarch64", None, None),
            InstallKind::MacOsAppBundle {
                app_bundle: PathBuf::from("/Applications/open-hf-2800.app"),
                arch: "arm64".into(),
            }
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn replaces_appimage_and_tarball_tree_atomically_with_permissions() {
        let root = std::env::temp_dir().join(format!("ohf_updater_swap_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // 1. AppImage atomic replacement
        let old_img = root.join("Open-HF-2800.AppImage");
        let new_img = root.join("downloaded.AppImage");
        fs::write(&old_img, b"v0.5.0-old").unwrap();
        fs::write(&new_img, b"v0.5.1-new-payload").unwrap();
        replace_appimage_in_place(&new_img, &old_img).unwrap();
        assert_eq!(fs::read(&old_img).unwrap(), b"v0.5.1-new-payload");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&old_img).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "replaced AppImage must be executable");
        }

        // 2. Tarball atomic tree replacement
        let src_tree = root.join("src_bundle");
        let dst_tree = root.join("dst_bundle");
        fs::create_dir_all(src_tree.join("licenses")).unwrap();
        fs::create_dir_all(&dst_tree).unwrap();
        fs::write(src_tree.join("ohf-gui"), b"new-gui-bin").unwrap();
        fs::write(src_tree.join("ohf-modemd"), b"new-modemd-bin").unwrap();
        fs::write(src_tree.join("BUILD-VERSION.txt"), b"0.5.1-beta.1\n").unwrap();
        fs::write(src_tree.join("licenses/CRATES.txt"), b"MIT").unwrap();
        fs::write(dst_tree.join("ohf-gui"), b"old-gui-bin").unwrap();

        replace_dir_tree_atomic(&src_tree, &dst_tree).unwrap();
        assert_eq!(fs::read(dst_tree.join("ohf-gui")).unwrap(), b"new-gui-bin");
        assert_eq!(fs::read(dst_tree.join("ohf-modemd")).unwrap(), b"new-modemd-bin");
        assert_eq!(
            fs::read_to_string(dst_tree.join("BUILD-VERSION.txt")).unwrap(),
            "0.5.1-beta.1\n"
        );
        assert_eq!(fs::read_to_string(dst_tree.join("licenses/CRATES.txt")).unwrap(), "MIT");

        // 3. Linux pkexec + manual fallback command formatting (including spaces/quotes in path)
        let tricky = Path::new("/tmp/my updates/open-hf-2800.pkg.tar.zst");
        let (arch_args, arch_manual) =
            build_linux_pkg_install_commands(LinuxPkgManager::ArchPacman, tricky);
        assert_eq!(
            arch_args,
            vec!["pacman", "-U", "--noconfirm", "/tmp/my updates/open-hf-2800.pkg.tar.zst"]
        );
        assert_eq!(
            arch_manual,
            "sudo pacman -U '/tmp/my updates/open-hf-2800.pkg.tar.zst'"
        );
        let (deb_args, deb_manual) =
            build_linux_pkg_install_commands(LinuxPkgManager::DebianDpkg, tricky);
        assert_eq!(
            deb_args,
            vec!["apt-get", "install", "-y", "/tmp/my updates/open-hf-2800.pkg.tar.zst"]
        );
        assert_eq!(
            deb_manual,
            "sudo apt install -y '/tmp/my updates/open-hf-2800.pkg.tar.zst'"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn strips_deleted_suffix_from_replaced_exe_path() {
        assert_eq!(
            strip_deleted_exe_suffix(PathBuf::from("/usr/bin/ohf-gui (deleted)")),
            PathBuf::from("/usr/bin/ohf-gui")
        );
        assert_eq!(
            strip_deleted_exe_suffix(PathBuf::from("/usr/bin/ohf-gui")),
            PathBuf::from("/usr/bin/ohf-gui")
        );
    }

    #[test]
    fn tree_replace_leaves_install_unchanged_when_staging_fails() {
        let root = std::env::temp_dir().join(format!("ohf_updater_twophase_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("share")).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("ohf-gui"), b"new-gui").unwrap();
        fs::write(src.join("share").join("icon.png"), b"new-icon").unwrap();
        fs::write(dst.join("ohf-gui"), b"old-gui").unwrap();
        // A plain file where the tarball has a directory makes staging fail partway.
        fs::write(dst.join("share"), b"not-a-dir").unwrap();

        assert!(replace_dir_tree_atomic(&src, &dst).is_err());
        assert_eq!(fs::read(dst.join("ohf-gui")).unwrap(), b"old-gui");
        let leftovers: Vec<_> = fs::read_dir(&dst)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".ohf-upd-"))
            .collect();
        assert!(leftovers.is_empty(), "staged temp files must be cleaned up");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tarball_update_without_relaunch_applies_and_asks_user_to_restart() {
        let root = std::env::temp_dir().join(format!("ohf_norelaunch_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bundle = root.join("src").join("open-hf-2800-9.9.9-linux-x86_64");
        let app_dir = root.join("install");
        let stage = root.join("stage");
        fs::create_dir_all(&bundle).unwrap();
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage).unwrap();
        // A "binary" that would leave a marker if anything relaunched it.
        let marker = root.join("relaunched");
        fs::write(
            bundle.join("ohf-gui"),
            format!("#!/bin/sh\ntouch {}\n", shell_quote_posix(&marker)),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(bundle.join("ohf-gui"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(app_dir.join("ohf-gui"), b"old").unwrap();
        let tarball = root.join("update.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(root.join("src"))
            .arg("open-hf-2800-9.9.9-linux-x86_64")
            .status()
            .unwrap();
        assert!(status.success());

        let kind = InstallKind::LinuxTarball {
            app_dir: app_dir.clone(),
            arch: "x86_64".into(),
        };
        let mut stopped = 0;
        let res = apply_verified_update(&kind, "9.9.9", &tarball, &stage, false, || stopped += 1);
        let Ok(ApplyUpdateResult::Relaunching { detail }) = res else {
            panic!("expected applied update, got {res:?}");
        };
        assert!(detail.contains("start it again"), "detail: {detail}");
        assert_eq!(stopped, 1);
        assert!(fs::read_to_string(app_dir.join("ohf-gui")).unwrap().contains("touch"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!marker.exists(), "nothing may be relaunched when relaunch is off");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inno_args_add_relaunch_only_when_requested() {
        let dir = Path::new("C:\\open-hf-2800");
        assert!(build_inno_upgrade_args(dir, true).contains(&"/relaunch=1".to_owned()));
        assert!(!build_inno_upgrade_args(dir, false).iter().any(|a| a.starts_with("/relaunch")));
    }

    #[cfg(unix)]
    #[test]
    fn relaunch_helper_waits_for_parent_then_execs_program() {
        let root = std::env::temp_dir().join(format!("ohf_relaunch_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let marker = root.join("relaunched");

        let mut sleeper = Command::new("sleep").arg("0.5").spawn().unwrap();
        let sleeper_pid = sleeper.id();
        // Reap it as soon as it exits; an unreaped zombie still answers `kill -0`.
        let reaper = std::thread::spawn(move || sleeper.wait());
        let started = std::time::Instant::now();
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(RELAUNCH_AFTER_EXIT_SCRIPT)
            .arg("ohf-relaunch")
            .arg(sleeper_pid.to_string())
            .arg("/bin/sh")
            .arg("-c")
            .arg(format!("echo ok > {}", shell_quote_posix(&marker)))
            .status()
            .unwrap();
        let _ = reaper.join();
        assert!(status.success());
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(400),
            "helper must wait for the old process to exit"
        );
        assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "ok");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn macos_swap_helper_replaces_bundle_and_rolls_back_on_missing_stage() {
        let root = std::env::temp_dir().join(format!("ohf_macos_swap_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let target_app = root.join("open-hf-2800.app");
        let stage_root = root.join("stage");
        let staged_app = stage_root.join("open-hf-2800.app");

        fs::create_dir_all(target_app.join("Contents/MacOS")).unwrap();
        fs::create_dir_all(staged_app.join("Contents/MacOS")).unwrap();
        fs::write(target_app.join("Contents/MacOS/ohf-gui"), b"v0.5.0").unwrap();
        fs::write(staged_app.join("Contents/MacOS/ohf-gui"), b"v0.5.1").unwrap();

        // 1. Happy path: swaps old -> new and cleans up backup + stage_root
        let status = Command::new("/bin/sh")
            .env("OHF_UPDATER_SKIP_RELAUNCH", "1")
            .arg("-c")
            .arg(MACOS_SWAP_HELPER_SCRIPT)
            .arg("ohf-macos-updater")
            .arg("99999999")
            .arg(&staged_app)
            .arg(&target_app)
            .arg(&stage_root)
            .status()
            .expect("run swap helper");
        assert!(status.success(), "swap helper failed: {status}");
        assert_eq!(
            fs::read(target_app.join("Contents/MacOS/ohf-gui")).unwrap(),
            b"v0.5.1"
        );
        assert!(!root.join("open-hf-2800.app.ohf-update-bak").exists());
        assert!(!stage_root.exists());

        // 2. Rollback path: missing staged_app restores original bundle cleanly
        let bad_stage = root.join("missing.app");
        let fail_status = Command::new("/bin/sh")
            .env("OHF_UPDATER_SKIP_RELAUNCH", "1")
            .arg("-c")
            .arg(MACOS_SWAP_HELPER_SCRIPT)
            .arg("ohf-macos-updater")
            .arg("99999999")
            .arg(&bad_stage)
            .arg(&target_app)
            .arg(&stage_root)
            .status()
            .expect("run failing swap helper");
        assert!(!fail_status.success());
        assert_eq!(
            fs::read(target_app.join("Contents/MacOS/ohf-gui")).unwrap(),
            b"v0.5.1",
            "original bundle must be restored on failed swap"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fallback_checksums_filename_tracks_architecture() {
        assert_eq!(
            InstallKind::LinuxArchPkg {
                arch: "x86_64".into()
            }
            .fallback_checksums_filename(),
            Some("SHA256SUMS-arch-x86_64.txt")
        );
        assert_eq!(
            InstallKind::LinuxArchPkg {
                arch: "aarch64".into()
            }
            .fallback_checksums_filename(),
            Some("SHA256SUMS-arch-aarch64.txt")
        );
        assert_eq!(
            InstallKind::MacOsAppBundle {
                app_bundle: PathBuf::from("/Applications/open-hf-2800.app"),
                arch: "arm64".into(),
            }
            .fallback_checksums_filename(),
            Some("SHA256SUMS-macos-arm64.txt")
        );
        assert_eq!(
            InstallKind::MacOsAppBundle {
                app_bundle: PathBuf::from("/Applications/open-hf-2800.app"),
                arch: "x86_64".into(),
            }
            .fallback_checksums_filename(),
            Some("SHA256SUMS-macos-x86_64.txt")
        );
    }

    #[test]
    fn pkexec_failure_distinguishes_cancel_from_missing_agent() {
        assert!(describe_pkexec_failure(126, "").contains("canceled"));
        let no_agent = describe_pkexec_failure(127, "");
        assert!(no_agent.contains("polkit authentication agent"), "{no_agent}");
        assert!(!no_agent.contains("canceled"), "{no_agent}");
        let with_err = describe_pkexec_failure(127, "No authentication agent found");
        assert!(with_err.contains("No authentication agent found"), "{with_err}");
        assert!(describe_pkexec_failure(1, "dpkg locked").contains("dpkg locked"));
    }
}
