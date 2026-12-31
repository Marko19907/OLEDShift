use std::{
    collections::HashSet,
    ffi::{
        c_void,
        OsString
    },
    mem,
    os::{
        windows::ffi::OsStringExt
    },
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use lazy_static::lazy_static;
use libloading::Library;
use rand::RngExt;
use windows::{
    core::BOOL,
    Win32::{
        Foundation::{FALSE, HWND, LPARAM, RECT, TRUE},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MonitorFromWindow},
        UI::{
            Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage},
            WindowsAndMessaging::{
                EnumWindows,
                GetClassNameW,
                GetGUIThreadInfo,
                GetSystemMetrics,
                GetWindowPlacement,
                GetWindowRect,
                GetWindowThreadProcessId,
                GUITHREADINFO,
                HWND_TOP,
                IsIconic,
                IsWindowVisible,
                IsZoomed,
                SetWindowPos,
                SM_CYSCREEN,
                SPI_GETCLIENTAREAANIMATION,
                SPI_GETWORKAREA,
                SW_SHOWMAXIMIZED,
                SWP_ASYNCWINDOWPOS,
                SWP_NOACTIVATE,
                SWP_NOSIZE,
                SWP_NOZORDER,
                SystemParametersInfoW,
                WINDOWPLACEMENT,
            },
        },
    },
};

use crate::app::controller::{ENABLED_MONITORS, MAX_MOVE};
use crate::platform::monitor_info::{get_display_device_info, get_monitor_info_ex, monitor_device_name};


lazy_static! {
    /// A set of window classes that should be excluded from being moved.
    static ref CLASS_EXCLUSIONS: HashSet<&'static str> = {
        [
            "#32768", // OLEDShift right click menu
            "NarratorHelperWindow", // A small circle/line, more info here: https://github.com/Marko19907/OLEDShift/issues/12
            "TopLevelWindowForOverflowXamlIsland", // "Hidden Icon Menu", the flyout menu that appears when you click the arrow on the taskbar
            "Shell_TrayWnd", // Taskbar
            "Shell_SecondaryTrayWnd", // Taskbar on secondary monitors
        ].iter().cloned().collect()
    };
}

struct IsWindowArrangedFn {
    _user32: Library,
    func: unsafe extern "system" fn(HWND) -> BOOL,
}

/// A function pointer to the IsWindowArranged function in user32.dll
static IS_WINDOW_ARRANGED: OnceLock<Option<IsWindowArrangedFn>> = OnceLock::new();

fn is_taskbar_auto_hidden() -> bool {
    let mut app_bar_data: APPBARDATA = unsafe { std::mem::zeroed() };
    app_bar_data.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut app_bar_data) as u32 };
    return (state & ABS_AUTOHIDE) != 0;
}

fn get_taskbar_height() -> i32 {
    let mut work_area_rect: RECT = unsafe { mem::zeroed() };
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut work_area_rect as *mut _ as *mut c_void), Default::default());
    }
    let screen_height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    return screen_height - (work_area_rect.bottom - work_area_rect.top);
}

/// Loads the undocumented IsWindowArranged function from user32.dll
/// It's actually provided by the windows crate but I'm leaving it like this to preserve Windows 7 compatibility
fn is_window_snapped(hwnd: HWND) -> bool {
    let is_window_arranged = IS_WINDOW_ARRANGED.get_or_init(|| unsafe {
        let user32 = Library::new("user32.dll").ok()?;
        let func = *user32
            .get::<unsafe extern "system" fn(HWND) -> BOOL>(b"IsWindowArranged")
            .ok()?;

        Some(IsWindowArrangedFn {
            _user32: user32,
            func,
        })
    });

    return is_window_arranged
        .as_ref()
        .map(|is_window_arranged| unsafe { (is_window_arranged.func)(hwnd) != FALSE })
        .unwrap_or(false);
}

/// Returns the smallest screen size in the form (width, height).
pub fn get_smallest_screen_size() -> Option<(i32, i32)> {
    let mut screen_sizes: Vec<(i32, i32)> = Vec::new();

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_display_monitors_callback),
            LPARAM(&mut screen_sizes as *mut _ as isize),
        );
    }

    return screen_sizes.into_iter().min();
}

unsafe extern "system" fn enum_display_monitors_callback(
    _hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // SAFETY: get_smallest_screen_size passes this Vec for the duration of the enumeration.
    let screen_sizes = unsafe { &mut *(lparam.0 as *mut Vec<(i32, i32)>) };

    let mut monitor_info = MONITORINFOEXW::default();
    monitor_info.monitorInfo.cbSize = mem::size_of::<MONITORINFOEXW>() as u32;

    // SAFETY: The callback receives a valid monitor handle and cbSize describes the output buffer.
    let _ = unsafe { GetMonitorInfoW(_hmonitor, &mut monitor_info as *mut _ as *mut MONITORINFO) };

    let width = monitor_info.monitorInfo.rcMonitor.right - monitor_info.monitorInfo.rcMonitor.left;
    let height = monitor_info.monitorInfo.rcMonitor.bottom - monitor_info.monitorInfo.rcMonitor.top;

    screen_sizes.push((width, height));

    return TRUE;
}

/// Returns true if the window is visible.
fn is_window_visible(hwnd: HWND) -> bool {
    return unsafe { IsWindowVisible(hwnd) != FALSE };
}

/// Returns true if the window is maximized.
fn is_window_maximized(wp: &WINDOWPLACEMENT) -> bool {
    return wp.showCmd == SW_SHOWMAXIMIZED.0 as u32;
}

/// Returns true if the window should be excluded from being moved based on its title or class.
fn is_excluded(hwnd: HWND) -> bool {
    // Get the window class
    let mut class_name = [0u16; 1024];
    let class_length = unsafe { GetClassNameW(hwnd, &mut class_name) } as usize;
    let class_name = OsString::from_wide(&class_name[..class_length]);

    return CLASS_EXCLUSIONS.contains(class_name.to_str().unwrap_or(""));
}

/// Returns true if we should move the window based on the monitor it's on.
/// The window should be moved if it's not in the settings file, or if it's in the settings file and enabled.
fn is_monitor_included(h_monitor: &HMONITOR) -> bool {
    if let Some(mon_info_ex) = get_monitor_info_ex(*h_monitor) {
        let raw_name = monitor_device_name(&mon_info_ex);

        if let Some((_, device_id)) = get_display_device_info(&raw_name) {
            let enabled = ENABLED_MONITORS.lock().unwrap();

            if !enabled.contains_key(&device_id) {
                return true; // If the monitor is not in the settings file, we should move the window.
            }

            return *enabled.get(&device_id).unwrap_or(&false);
        }
    }

    return false;
}


const SHIFT_DURATION: Duration = Duration::from_millis(200);
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

struct WindowShift {
    hwnd: HWND,
    start: (i32, i32),
    target: (i32, i32),
    // Used to skip duplicate position requests between frames.
    last_requested_position: (i32, i32),
}

/// Requests the position and returns whether this shift can continue.
fn move_shift_to(shift: &mut WindowShift, position: (i32, i32)) -> bool {
    if !can_animate_window(shift.hwnd) {
        return false;
    }

    if position == shift.last_requested_position {
        return true;
    }

    let result = unsafe {
        SetWindowPos(
            shift.hwnd,
            None,
            position.0,
            position.1,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
    };
    if result.is_err() {
        return false;
    }

    shift.last_requested_position = position;
    return true;
}

fn position_at(start: (i32, i32), target: (i32, i32), progress: f64) -> (i32, i32) {
    // Smoothstep gives an ease-in/ease-out transition.
    let eased = progress * progress * (3.0 - 2.0 * progress);
    let interpolate = |from: i32, to: i32| {
        (f64::from(from) + (f64::from(to) - f64::from(from)) * eased).round() as i32
    };
    return (interpolate(start.0, target.0), interpolate(start.1, target.1));
}

fn can_animate_window(hwnd: HWND) -> bool {
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if thread_id == 0
        || unsafe { IsIconic(hwnd) != FALSE || IsZoomed(hwnd) != FALSE }
        || !is_window_visible(hwnd)
        || is_window_snapped(hwnd)
    {
        return false;
    }

    let mut info = GUITHREADINFO {
        cbSize: mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(thread_id, &mut info) }.is_err() {
        // Continue using the eligibility checks above if the drag/resize state is unavailable.
        return true;
    }
    return info.hwndMoveSize != hwnd;
}

/// Moves immediately, or appends an animation plan when a collection is supplied.
fn move_window(hwnd: HWND, animation_shifts: Option<&mut Vec<WindowShift>>) {
    if !is_window_visible(hwnd) {
        return;
    }

    let mut wp: WINDOWPLACEMENT = unsafe { mem::zeroed() };
    wp.length = mem::size_of::<WINDOWPLACEMENT>() as u32;
    unsafe {
        let _ = GetWindowPlacement(hwnd, &mut wp);
    }

    if is_window_maximized(&wp) || is_window_snapped(hwnd) || is_excluded(hwnd) {
        return;
    }

    let h_monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };

    if !is_monitor_included(&h_monitor) {
        return;
    }

    let mut monitor_info: MONITORINFO = unsafe { mem::zeroed() };
    monitor_info.cbSize = mem::size_of::<MONITORINFO>() as u32;
    unsafe {
        let _ = GetMonitorInfoW(h_monitor, &mut monitor_info);
    }

    let screen_width = monitor_info.rcMonitor.right - monitor_info.rcMonitor.left;
    let screen_height = monitor_info.rcMonitor.bottom - monitor_info.rcMonitor.top;
    let window_width = wp.rcNormalPosition.right - wp.rcNormalPosition.left;
    let window_height = wp.rcNormalPosition.bottom - wp.rcNormalPosition.top;

    // Check if the window is smaller than the screen, might not be true if the window is a game
    if !(window_width <= screen_width && window_height <= screen_height) {
        return;
    }

    let (max_x, max_y) = MAX_MOVE.lock().map(|guard| *guard).unwrap_or((50, 50));

    let max_move_x = i32::min(max_x, screen_width - window_width);
    let max_move_y = i32::min(max_y, screen_height - window_height);

    let mut rng = rand::rng();
    let random_x = wp.rcNormalPosition.left + rng.random_range(0..(2 * max_move_x + 1)) - max_move_x;
    let random_y = wp.rcNormalPosition.top + rng.random_range(0..(2 * max_move_y + 1)) - max_move_y;

    let random_x = i32::max(monitor_info.rcMonitor.left, i32::min(random_x, monitor_info.rcMonitor.right - window_width));
    let mut random_y = i32::max(monitor_info.rcMonitor.top, i32::min(random_y, monitor_info.rcMonitor.bottom - window_height));

    let taskbar_height = get_taskbar_height();

    if is_taskbar_auto_hidden() {
        random_y = i32::max(random_y, monitor_info.rcMonitor.top + taskbar_height);
    } else {
        random_y = i32::min(random_y, monitor_info.rcMonitor.bottom - window_height - taskbar_height);
    }

    let mut current_rect: RECT = unsafe { mem::zeroed() };
    let has_current_rect = unsafe { GetWindowRect(hwnd, &mut current_rect) }.is_ok();

    if let Some(animation_shifts) = animation_shifts {
        let start = (current_rect.left, current_rect.top);
        let target = (random_x, random_y);
        if has_current_rect && start != target {
            animation_shifts.push(WindowShift {
                hwnd,
                start,
                target,
                last_requested_position: start,
            });
        }
        return;
    }

    let (current_width, current_height) = if has_current_rect {
        (
            current_rect.right - current_rect.left,
            current_rect.bottom - current_rect.top,
        )
    } else {
        (window_width, window_height)
    };

    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), random_x, random_y, current_width, current_height, SWP_NOSIZE | SWP_NOZORDER);
    }

    return;
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, context: LPARAM) -> BOOL {
    // move_all_windows supplies zero for immediate moves, or a vector valid for the enumeration.
    let animation_shifts = unsafe { (context.0 as *mut Vec<WindowShift>).as_mut() };
    move_window(hwnd, animation_shifts);
    return TRUE;
}

fn windows_animations_enabled() -> bool {
    let mut enabled = FALSE;
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut BOOL).cast::<c_void>()),
            Default::default(),
        )
    };
    return result.is_ok() && enabled != FALSE;
}

pub fn move_all_windows(animate: bool) {
    if !animate || !windows_animations_enabled() {
        unsafe {
            let _ = EnumWindows(Some(enum_windows_proc), LPARAM(0));
        }
        return;
    }

    let mut shifts: Vec<WindowShift> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_windows_proc),
            LPARAM(&mut shifts as *mut _ as isize),
        );
    }
    animate_window_shifts(shifts);
}

fn animate_window_shifts(mut shifts: Vec<WindowShift>) {
    let started = Instant::now();
    while !shifts.is_empty() {
        let elapsed = started.elapsed();
        if elapsed >= SHIFT_DURATION {
            break;
        }

        let progress = elapsed.as_secs_f64() / SHIFT_DURATION.as_secs_f64();
        shifts.retain_mut(|shift| {
            let position = position_at(shift.start, shift.target, progress);
            return move_shift_to(shift, position);
        });

        if shifts.is_empty() {
            break;
        }

        let next_frame = (elapsed + FRAME_INTERVAL).min(SHIFT_DURATION);
        thread::sleep(next_frame.saturating_sub(started.elapsed()));
    }

    // Request the final destination even when the last timed frame fell short.
    for shift in &mut shifts {
        move_shift_to(shift, shift.target);
    }
}
