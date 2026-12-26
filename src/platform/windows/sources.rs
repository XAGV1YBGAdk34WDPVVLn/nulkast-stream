use crate::platform::{CaptureSource, CaptureTarget};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

pub fn enumerate_sources() -> Vec<CaptureSource> {
    let mut sources = Vec::new();

    // 1. Enumerate Monitors first
    let mut monitors: Vec<CaptureSource> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut monitors as *mut Vec<CaptureSource> as isize),
        );
    }

    // 2. Enumerate capturable application/game windows
    let mut windows_list: Vec<CaptureSource> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_proc),
            LPARAM(&mut windows_list as *mut Vec<CaptureSource> as isize),
        );
    }

    windows_list.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    sources.extend(windows_list);
    sources.extend(monitors);
    sources
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<CaptureSource>);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let label = if GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
        let w = info.monitorInfo.rcMonitor.right - info.monitorInfo.rcMonitor.left;
        let h = info.monitorInfo.rcMonitor.bottom - info.monitorInfo.rcMonitor.top;
        let primary = if (info.monitorInfo.dwFlags & 1) != 0 {
            " (Primary)"
        } else {
            ""
        };
        format!("[Display {}]{} {}x{}", list.len() + 1, primary, w, h)
    } else {
        format!("[Display {}]", list.len() + 1)
    };
    list.push(CaptureSource {
        label,
        target: CaptureTarget::Monitor {
            hmonitor: hmonitor.0 as isize,
        },
    });
    BOOL(1)
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return BOOL(1);
    }

    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }

    let mut cloaked: u32 = 0;
    let _ = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    );
    if cloaked != 0 {
        return BOOL(1);
    }

    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return BOOL(1);
    }

    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = GetWindowTextW(hwnd, &mut buf);
    if copied <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string();
    if title.is_empty() || title == "Program Manager" || title.starts_with("NulKast") {
        return BOOL(1);
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));

    let short_title = crate::platform::truncate_label(&title, 56);
    let list = &mut *(lparam.0 as *mut Vec<CaptureSource>);
    list.push(CaptureSource {
        label: format!("{short_title} (PID {pid})"),
        target: CaptureTarget::Window {
            hwnd: hwnd.0 as isize,
            pid,
        },
    });
    BOOL(1)
}
