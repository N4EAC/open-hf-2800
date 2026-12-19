//! `ohf-gui` — High-refresh-rate (60-144+ Hz) native `egui`/`wgpu` operator client for `open-hf-2800`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod deep_snr_tab;
mod demo_seed;
mod rf_deck;
mod ui;
mod waterfall_gpu;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use eframe::egui_wgpu::{wgpu, WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use ohf_app::{AppController, ClientConfig};

use crate::ui::OhfGuiApp;
use crate::waterfall_gpu::WaterfallGpuResources;

/// Resolve which wgpu backends to enable on startup.
///
/// On Windows, enable DirectX 12 and OpenGL (`DX12 | GL`) while excluding Vulkan
/// unless explicitly requested via `WGPU_BACKEND`. That keeps `vulkan-1.dll` and
/// legacy Intel Vulkan ICDs such as `igvk64.dll` from being loaded on startup (#47),
/// while still allowing older hardware GPUs that `wgpu` skips on DX12 (e.g. 5th-gen
/// Intel Iris 6100, #52) to run hardware-accelerated on OpenGL instead of falling
/// back to the CPU `Microsoft Basic Render Driver`.
fn resolve_instance_backends(
    is_windows: bool,
    env_override: Option<wgpu::Backends>,
    default_backends: wgpu::Backends,
) -> wgpu::Backends {
    if let Some(backends) = env_override {
        return backends;
    }
    if is_windows {
        wgpu::Backends::DX12 | wgpu::Backends::GL
    } else {
        default_backends
    }
}

/// Rank a graphics adapter by device tier and backend preference (lower is better).
fn adapter_rank(
    device_type: wgpu::DeviceType,
    backend: wgpu::Backend,
    prefer_dx12: bool,
) -> (u8, u8) {
    let dev_rank = match device_type {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Cpu => 3,
        wgpu::DeviceType::Other => 4,
    };
    let backend_rank = if prefer_dx12 {
        match backend {
            wgpu::Backend::Dx12 => 0,
            wgpu::Backend::Metal | wgpu::Backend::Vulkan => 1,
            wgpu::Backend::Gl => 2,
            _ => 3,
        }
    } else {
        match backend {
            wgpu::Backend::Dx12 | wgpu::Backend::Metal | wgpu::Backend::Vulkan => 0,
            wgpu::Backend::Gl => 1,
            _ => 2,
        }
    };
    (dev_rank, backend_rank)
}

/// Select the best surface-compatible GPU adapter, falling back cleanly to
/// software rasterizers (Windows WARP / Linux llvmpipe) on RDP, VMs, and older rigs.
fn select_wgpu_adapter(
    adapters: &[wgpu::Adapter],
    compatible_surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    let mut best: Option<((u8, u8), &wgpu::Adapter)> = None;
    for adapter in adapters {
        if let Some(surface) = compatible_surface {
            if !adapter.is_surface_supported(surface) {
                continue;
            }
        }
        let info = adapter.get_info();
        let key = adapter_rank(info.device_type, info.backend, cfg!(windows));
        if best.map(|(k, _)| key < k).unwrap_or(true) {
            best = Some((key, adapter));
        }
    }
    if let Some((_, adapter)) = best {
        return Ok(adapter.clone());
    }
    let found: Vec<String> = adapters
        .iter()
        .map(|a| {
            let i = a.get_info();
            format!("{} ({:?}/{:?})", i.name, i.device_type, i.backend)
        })
        .collect();
    Err(format!(
        "No compatible graphics adapter found (enumerated: [{}])",
        found.join(", ")
    ))
}

struct CliArgs {
    profile: Option<String>,
    capture_docs: Option<PathBuf>,
}

fn parse_cli_args() -> CliArgs {
    let mut profile = None;
    let mut capture_docs = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" || arg == "-p" {
            profile = args.next().filter(|s| !s.trim().is_empty());
        } else if let Some(rest) = arg.strip_prefix("--profile=") {
            if !rest.trim().is_empty() {
                profile = Some(rest.trim().to_owned());
            }
        } else if arg == "--capture-docs" {
            capture_docs = args.next().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        } else if let Some(rest) = arg.strip_prefix("--capture-docs=") {
            if !rest.trim().is_empty() {
                capture_docs = Some(PathBuf::from(rest.trim()));
            }
        }
    }
    CliArgs {
        profile,
        capture_docs,
    }
}

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/open-hf-2800-256.png");

/// Build the per-profile named mutex identifier for the single-instance guard.
#[cfg(any(windows, test))]
fn single_instance_mutex_name(profile: Option<&str>) -> String {
    let suffix = match profile.map(str::trim).filter(|s| !s.is_empty()) {
        None => "default".to_owned(),
        Some(p) => {
            let clean: String = p
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("profile-{clean}")
        }
    };
    format!("Local\\open-hf-2800-gui-{suffix}")
}

#[cfg(windows)]
fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Process-lifetime single-instance guard (`CreateMutexW` on Windows, no-op stub elsewhere).
#[cfg(windows)]
struct SingleInstanceGuard {
    handle: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    fn acquire_named(mutex_name: &str) -> Option<Self> {
        use std::ffi::c_void;
        const ERROR_ALREADY_EXISTS: u32 = 183;

        extern "system" {
            fn CreateMutexW(
                attrs: *const c_void,
                initial_owner: i32,
                name: *const u16,
            ) -> *mut c_void;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        let wide = to_wide_nul(mutex_name);
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if handle.is_null() {
                // Unexpected OS error: do not block the user from launching.
                return Some(Self {
                    handle: std::ptr::null_mut(),
                });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
    }

    fn acquire(profile: Option<&str>) -> Option<Self> {
        Self::acquire_named(&single_instance_mutex_name(profile))
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;
        extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
fn focus_existing_window(title: &str) -> bool {
    use std::ffi::c_void;
    const SW_RESTORE: i32 = 9;

    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut c_void;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn ShowWindow(hwnd: *mut c_void, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }

    let wide = to_wide_nul(title);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
        true
    }
}

#[cfg(not(windows))]
struct SingleInstanceGuard;

#[cfg(not(windows))]
impl SingleInstanceGuard {
    fn acquire(_profile: Option<&str>) -> Option<Self> {
        Some(Self)
    }
}

fn load_app_icon() -> Option<egui::IconData> {
    match eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        Ok(icon) => Some(icon),
        Err(err) => {
            eprintln!("[ohf-gui] warning: failed to decode embedded app icon: {err}");
            None
        }
    }
}

fn main() -> eframe::Result<()> {
    let cli = parse_cli_args();
    let title = match &cli.profile {
        Some(p) => format!("open-hf-2800 [{p}] — HF Digital Transceiver Client"),
        None => "open-hf-2800 — HF Digital Transceiver Client".to_owned(),
    };

    let _single_instance = if cli.capture_docs.is_none() {
        match SingleInstanceGuard::acquire(cli.profile.as_deref()) {
            Some(guard) => Some(guard),
            None => {
                eprintln!("[ohf-gui] Another open-hf-2800 instance is already running for this profile.");
                #[cfg(windows)]
                {
                    let focused = focus_existing_window(&title);
                    if !focused && std::env::var_os("CI").is_none() {
                        rfd::MessageDialog::new()
                            .set_level(rfd::MessageLevel::Info)
                            .set_title("open-hf-2800 is already running")
                            .set_description(
                                "Another open-hf-2800 window is already open for this profile.\n\nSwitch to the existing window, or launch with --profile <name> to run a separate transceiver profile.",
                            )
                            .show();
                    }
                }
                return Ok(());
            }
        }
    } else {
        None
    };

    let mut wgpu_setup = WgpuSetupCreateNew {
        native_adapter_selector: Some(Arc::new(select_wgpu_adapter)),
        ..WgpuSetupCreateNew::without_display_handle()
    };
    wgpu_setup.instance_descriptor.backends = resolve_instance_backends(
        cfg!(windows),
        wgpu::Backends::from_env(),
        wgpu_setup.instance_descriptor.backends,
    );
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_app_id("open-hf-2800")
        .with_inner_size([1240.0, 820.0])
        .with_min_inner_size([920.0, 620.0]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: WgpuConfiguration {
            wgpu_setup: WgpuSetup::CreateNew(wgpu_setup),
            ..WgpuConfiguration::default()
        },
        ..Default::default()
    };

    #[cfg(windows)]
    let is_capture = cli.capture_docs.is_some();
    let res = eframe::run_native(
        "open-hf-2800",
        options,
        Box::new(move |cc| {
            // Lock crisp dark SDR instrument theme (even when Windows/macOS is in Light Mode)
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = egui::Color32::from_rgb(16, 21, 30);
            visuals.window_fill = egui::Color32::from_rgb(20, 26, 36);
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, visuals);

            let mut gpu_adapter_info = None;
            let mut gpu_is_software = false;
            if let Some(wgpu_state) = &cc.wgpu_render_state {
                WaterfallGpuResources::init(wgpu_state);
                let info = wgpu_state.adapter.get_info();
                gpu_is_software = matches!(info.device_type, wgpu::DeviceType::Cpu);
                let desc = if gpu_is_software {
                    format!("{} ({:?}, software CPU)", info.name, info.backend)
                } else {
                    format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type)
                };
                eprintln!("[ohf-gui] graphics adapter: {desc}");
                gpu_adapter_info = Some(desc);
            }

            let egui_ctx = cc.egui_ctx.clone();
            let wake_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                egui_ctx.request_repaint();
            });
            let mut cfg = if cli.capture_docs.is_some() {
                ClientConfig::default()
            } else {
                ClientConfig::load_profile(cli.profile.as_deref())
            };
            if gpu_is_software
                && !cfg.first_run_complete
                && cfg.waterfall_fps > ohf_app::SOFTWARE_RENDERER_MAX_WAKE_FPS
            {
                cfg.waterfall_fps = ohf_app::SOFTWARE_RENDERER_MAX_WAKE_FPS;
            }
            let ctrl = Arc::new(AppController::with_profile(cfg, cli.profile, wake_ui));
            {
                let mut st = ctrl.state.lock().unwrap();
                st.gpu_adapter_info = gpu_adapter_info;
                st.gpu_is_software = gpu_is_software;
                if cli.capture_docs.is_some() {
                    demo_seed::seed_demo_state(&mut st);
                }
            }
            Ok(Box::new(OhfGuiApp::new(ctrl, cli.capture_docs)))
        }),
    );
    #[cfg(windows)]
    if let Err(ref err) = res {
        if !is_capture && std::env::var_os("CI").is_none() {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("open-hf-2800 failed to start")
                .set_description(format!(
                    "Could not initialize the graphics window:\n\n{err}\n\nCheck graphics drivers or try updating DirectX 12 / Vulkan."
                ))
                .show();
        }
    }
    res
}

#[cfg(test)]
mod icon_tests {
    use super::*;

    #[test]
    fn embedded_app_icon_decodes_to_256x256_rgba() {
        let icon = load_app_icon().expect("embedded open-hf-2800-256.png must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        // Verify transparent corners and opaque center badge.
        assert_eq!(icon.rgba[3], 0, "top-left corner should be transparent");
        let center_alpha = icon.rgba[(128 * 256 + 128) * 4 + 3];
        assert_eq!(center_alpha, 255, "center of icon badge should be opaque");
    }

    #[test]
    fn windows_defaults_to_dx12_and_gl_excluding_vulkan() {
        let defaults = wgpu::Backends::PRIMARY | wgpu::Backends::GL;
        let win = resolve_instance_backends(true, None, defaults);
        assert_eq!(win, wgpu::Backends::DX12 | wgpu::Backends::GL);
        assert!(
            !win.contains(wgpu::Backends::VULKAN),
            "Windows default must exclude Vulkan to avoid legacy igvk64.dll crashes (#47)"
        );
        assert_eq!(
            resolve_instance_backends(false, None, defaults),
            defaults
        );
    }

    #[test]
    fn windows_honors_explicit_wgpu_backend_env_override() {
        let defaults = wgpu::Backends::PRIMARY | wgpu::Backends::GL;
        assert_eq!(
            resolve_instance_backends(true, Some(wgpu::Backends::VULKAN), defaults),
            wgpu::Backends::VULKAN
        );
        assert_eq!(
            resolve_instance_backends(true, Some(wgpu::Backends::all()), defaults),
            wgpu::Backends::all()
        );
    }

    #[test]
    fn windows_adapter_ranking_prefers_dx12_over_gl_and_hardware_gl_over_cpu_warp() {
        let igpu_dx12 = adapter_rank(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Dx12, true);
        let igpu_vk = adapter_rank(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Vulkan, true);
        let igpu_gl = adapter_rank(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Gl, true);
        let dgpu_dx12 = adapter_rank(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Dx12, true);
        let cpu_warp = adapter_rank(wgpu::DeviceType::Cpu, wgpu::Backend::Dx12, true);
        let cpu_gl = adapter_rank(wgpu::DeviceType::Cpu, wgpu::Backend::Gl, true);
        assert!(igpu_dx12 < igpu_vk, "Windows must prefer DX12 over Vulkan on same GPU");
        assert!(igpu_dx12 < igpu_gl, "Windows must prefer DX12 over GL when both support hardware GPU");
        assert!(dgpu_dx12 < igpu_dx12, "Discrete GPU should outrank integrated GPU");
        assert!(igpu_gl < cpu_warp, "Hardware OpenGL (e.g. Iris 6100, #52) must outrank CPU WARP");
        assert!(cpu_warp < cpu_gl, "Software fallback should prefer DX12 WARP over software GL");
    }

    #[test]
    fn single_instance_mutex_name_isolates_profiles_and_sanitizes() {
        assert_eq!(
            single_instance_mutex_name(None),
            "Local\\open-hf-2800-gui-default"
        );
        assert_eq!(
            single_instance_mutex_name(Some("  ")),
            "Local\\open-hf-2800-gui-default"
        );
        assert_eq!(
            single_instance_mutex_name(Some("Flex-6400 / Slice B")),
            "Local\\open-hf-2800-gui-profile-flex-6400___slice_b"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_single_instance_guard_blocks_duplicate_until_dropped() {
        let name = format!(
            "Local\\open-hf-2800-test-mutex-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let first = SingleInstanceGuard::acquire_named(&name).expect("first acquire succeeds");
        assert!(
            SingleInstanceGuard::acquire_named(&name).is_none(),
            "second concurrent acquire must detect ERROR_ALREADY_EXISTS"
        );
        drop(first);
        let third = SingleInstanceGuard::acquire_named(&name).expect("re-acquire after drop succeeds");
        drop(third);
    }
}
