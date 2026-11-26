#[cfg(windows)]
pub mod windows;

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    Window { hwnd: isize, pid: u32 },
    Monitor { hmonitor: isize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSource {
    pub label: String,
    pub target: CaptureTarget,
}

#[cfg(windows)]
pub use self::windows::sources::enumerate_sources;

#[cfg(not(windows))]
pub fn enumerate_sources() -> Vec<CaptureSource> {
    vec![CaptureSource {
        label: "[Demo] Simulated Game Window (non-Windows build)".to_string(),
        target: CaptureTarget::Window { hwnd: 0, pid: 0 },
    }]
}
