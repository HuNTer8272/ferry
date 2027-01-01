//! A notification-area ("tray") icon on Windows: shows that ferry is running
//! and how many files have arrived, with a menu to copy the phone link, open
//! the received folder, show the window, or quit.
//!
//! This talks to Windows directly through its C API (user32/shell32), the
//! same way `util.rs` does for the console colours. Everything that crosses
//! into Windows is `unsafe`: Rust can't check what C code does with our
//! pointers, so we promise to pass valid ones.
//!
//! On Linux and macOS these functions do nothing: there ferry runs as a
//! background service (`ferry install`), with its output in the system log.

/// Start the tray icon on its own thread. Never fails: if Windows refuses
/// (no desktop, e.g. over SSH), ferry simply runs without one.
///
/// `link_base` is the phone link without the key (`https://ip:port/?k=`);
/// the key is read from `key_file` when copying, so it's always the current one.
pub fn start(link_base: String, key_file: std::path::PathBuf, folder: String) {
    #[cfg(windows)]
    std::thread::spawn(move || win::run(link_base, key_file, folder));
    #[cfg(not(windows))]
    let _ = (link_base, key_file, folder);
}

/// Count one received file in the icon's tooltip.
pub fn file_received() {
    #[cfg(windows)]
    win::file_received();
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
    use std::sync::OnceLock;

    // Windows handles (windows, icons, menus...) are pointer-sized numbers.
    // Keeping them as `isize` lets us store them in atomics.
    type Handle = isize;
    type WndProc = extern "system" fn(Handle, u32, usize, isize) -> isize;

    // `#[repr(C)]`: lay the fields out exactly like the C struct, in this
    // order, with C's padding. Without it Rust may reorder fields.
    #[repr(C)]
    struct WndClassExW {
        size: u32,
        style: u32,
        wnd_proc: WndProc,
        cls_extra: i32,
        wnd_extra: i32,
        instance: Handle,
        icon: Handle,
        cursor: Handle,
        background: Handle,
        menu_name: *const u16,
        class_name: *const u16,
        icon_small: Handle,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Msg {
        hwnd: Handle,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
        private: u32,
    }

    #[repr(C)]
    struct NotifyIconData {
        size: u32,
        hwnd: Handle,
        id: u32,
        flags: u32,
        callback_message: u32,
        icon: Handle,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: [u8; 16],
        balloon_icon: Handle,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassExW(class: *const WndClassExW) -> u16;
        #[allow(clippy::too_many_arguments)]
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Handle,
            menu: Handle,
            instance: Handle,
            param: *mut c_void,
        ) -> Handle;
        fn DefWindowProcW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: Handle, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn PostMessageW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn RegisterWindowMessageW(name: *const u16) -> u32;
        fn CreatePopupMenu() -> Handle;
        fn AppendMenuW(menu: Handle, flags: u32, id: usize, text: *const u16) -> i32;
        fn TrackPopupMenu(menu: Handle, flags: u32, x: i32, y: i32, reserved: i32, hwnd: Handle, rect: *const c_void)
            -> i32;
        fn DestroyMenu(menu: Handle) -> i32;
        fn SetForegroundWindow(hwnd: Handle) -> i32;
        fn GetCursorPos(point: *mut Point) -> i32;
        fn ShowWindow(hwnd: Handle, cmd: i32) -> i32;
        fn CreateIcon(instance: Handle, w: i32, h: i32, planes: u8, bits: u8, and: *const u8, xor: *const u8) -> Handle;
        fn OpenClipboard(hwnd: Handle) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, mem: Handle) -> Handle;
        fn CloseClipboard() -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(msg: u32, data: *const NotifyIconData) -> i32;
        fn ShellExecuteW(
            hwnd: Handle,
            op: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> Handle;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Handle;
        fn GetConsoleWindow() -> Handle;
        fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
        fn GlobalLock(mem: Handle) -> *mut c_void;
        fn GlobalUnlock(mem: Handle) -> i32;
        fn GlobalFree(mem: Handle) -> Handle;
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }

    const WM_APP: u32 = 0x8000;
    /// Windows sends this when the icon is clicked.
    const WM_TRAY: u32 = WM_APP + 1;
    /// We post this to ourselves when a file arrives.
    const WM_RECEIVED: u32 = WM_APP + 2;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_CONTEXTMENU: u32 = 0x007B;
    const NIM_ADD: u32 = 0;
    const NIM_MODIFY: u32 = 1;
    const NIM_DELETE: u32 = 2;
    const NIF_MESSAGE: u32 = 0x01;
    const NIF_ICON: u32 = 0x02;
    const NIF_TIP: u32 = 0x04;
    const NIF_INFO: u32 = 0x10;
    const NIIF_INFO: u32 = 0x01;
    const MF_SEPARATOR: u32 = 0x800;
    const TPM_RIGHTBUTTON: u32 = 0x02;
    const TPM_NONOTIFY: u32 = 0x80;
    const TPM_RETURNCMD: u32 = 0x100;
    const SW_SHOWNORMAL: i32 = 1;
    const SW_RESTORE: i32 = 9;
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x02;

    // Menu item ids.
    const SHOW: usize = 1;
    const COPY_LINK: usize = 2;
    const OPEN_FOLDER: usize = 3;
    const QUIT: usize = 4;

    /// The window procedure below is called by Windows, so it can't take our
    /// data as an argument. These statics are how it reaches it. `OnceLock`
    /// is set once and then read from any thread; atomics can change safely
    /// from any thread without a lock.
    static INFO: OnceLock<(String, PathBuf, String)> = OnceLock::new(); // (link base, key file, folder)
    static HWND: AtomicIsize = AtomicIsize::new(0);
    static ICON: AtomicIsize = AtomicIsize::new(0);
    static RECEIVED: AtomicUsize = AtomicUsize::new(0);
    /// Explorer broadcasts this after it restarts; the icon must be re-added.
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    /// Rust strings are UTF-8; Windows wants UTF-16 ending in a 0.
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Copy text into a fixed-size UTF-16 field, cut to fit, 0-terminated.
    fn put_wide(field: &mut [u16], s: &str) {
        let units: Vec<u16> = s.encode_utf16().take(field.len() - 1).collect();
        field[..units.len()].copy_from_slice(&units);
        field[units.len()] = 0;
    }

    pub fn file_received() {
        RECEIVED.fetch_add(1, Ordering::Relaxed);
        let hwnd = HWND.load(Ordering::Relaxed);
        if hwnd != 0 {
            // Only the tray thread may touch its window's state, so ask it
            // to update the tooltip instead of doing it from here.
            unsafe { PostMessageW(hwnd, WM_RECEIVED, 0, 0) };
        }
    }

    pub fn run(link_base: String, key_file: PathBuf, folder: String) {
        let _ = INFO.set((link_base, key_file, folder));
        unsafe {
            let instance = GetModuleHandleW(null());
            let class_name = wide("ferry-tray");
            let class = WndClassExW {
                size: std::mem::size_of::<WndClassExW>() as u32,
                style: 0,
                wnd_proc,
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: 0,
                cursor: 0,
                background: 0,
                menu_name: null(),
                class_name: class_name.as_ptr(),
                icon_small: 0,
            };
            if RegisterClassExW(&class) == 0 {
                return no_tray("RegisterClassExW");
            }
            // A window that is never shown: it only receives the icon's
            // messages (clicks) and ours.
            let title = wide("ferry");
            let hwnd = CreateWindowExW(0, class_name.as_ptr(), title.as_ptr(), 0, 0, 0, 0, 0, 0, 0, instance, null_mut());
            if hwnd == 0 {
                return no_tray("CreateWindowExW");
            }
            HWND.store(hwnd, Ordering::Relaxed);
            ICON.store(make_icon(instance), Ordering::Relaxed);
            TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::Relaxed);
            if !add_icon(hwnd) {
                return no_tray("Shell_NotifyIconW"); // e.g. no desktop session
            }
            // Remove the icon when the console is closed or Ctrl+C is
            // pressed; otherwise a dead icon lingers until hovered.
            SetConsoleCtrlHandler(on_console_close, 1);

            // The message loop: wait for a message, hand it to wnd_proc.
            let mut msg = Msg::default();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// Say why there's no icon (ferry itself keeps running fine).
    fn no_tray(step: &str) {
        // `last_os_error` reads Windows' GetLastError() for us.
        eprintln!("note: no tray icon ({step} failed: {})", std::io::Error::last_os_error());
    }

    fn icon_data(hwnd: Handle) -> NotifyIconData {
        let mut data = NotifyIconData {
            size: std::mem::size_of::<NotifyIconData>() as u32,
            hwnd,
            id: 1,
            flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            callback_message: WM_TRAY,
            icon: ICON.load(Ordering::Relaxed),
            tip: [0; 128],
            state: 0,
            state_mask: 0,
            info: [0; 256],
            version: 0,
            info_title: [0; 64],
            info_flags: 0,
            guid: [0; 16],
            balloon_icon: 0,
        };
        let tip = match RECEIVED.load(Ordering::Relaxed) {
            0 => "ferry: ready for your phone".to_string(),
            1 => "ferry: 1 file received".to_string(),
            n => format!("ferry: {n} files received"),
        };
        put_wide(&mut data.tip, &tip);
        data
    }

    unsafe fn add_icon(hwnd: Handle) -> bool {
        Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd)) != 0
    }

    /// A small pop-up message from the icon.
    unsafe fn notify(hwnd: Handle, title: &str, text: &str) {
        let mut data = icon_data(hwnd);
        data.flags |= NIF_INFO;
        data.info_flags = NIIF_INFO;
        put_wide(&mut data.info_title, title);
        put_wide(&mut data.info, text);
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }

    extern "system" fn on_console_close(_event: u32) -> i32 {
        let hwnd = HWND.load(Ordering::Relaxed);
        unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd)) };
        0 // not handled: let Windows go on and close ferry as usual
    }

    /// Windows calls this for every message to our window.
    extern "system" fn wnd_proc(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize {
        unsafe {
            match msg {
                WM_TRAY => match lparam as u32 {
                    WM_LBUTTONUP => show_window(),
                    WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                    _ => {}
                },
                WM_RECEIVED => {
                    Shell_NotifyIconW(NIM_MODIFY, &icon_data(hwnd));
                }
                m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                    add_icon(hwnd);
                }
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        0
    }

    unsafe fn menu(hwnd: Handle) {
        let menu = CreatePopupMenu();
        for (id, text) in [(SHOW, "Show ferry window"), (COPY_LINK, "Copy phone link"), (OPEN_FOLDER, "Open received files")] {
            AppendMenuW(menu, 0, id, wide(text).as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, 0, QUIT, wide("Quit ferry").as_ptr());

        let mut at = Point::default();
        GetCursorPos(&mut at);
        // Without this the menu doesn't close when you click elsewhere.
        SetForegroundWindow(hwnd);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        let choice = TrackPopupMenu(menu, flags, at.x, at.y, 0, hwnd, null()) as usize;
        DestroyMenu(menu);
        PostMessageW(hwnd, 0, 0, 0); // WM_NULL, as the docs advise after a tray menu

        let Some((link_base, key_file, folder)) = INFO.get() else { return };
        match choice {
            SHOW => show_window(),
            COPY_LINK => {
                let key = std::fs::read_to_string(key_file).unwrap_or_default();
                if copy_to_clipboard(hwnd, &format!("{link_base}{}", key.trim())) {
                    notify(hwnd, "Phone link copied", "Send it to your phone, or scan the QR code in the ferry window.");
                }
            }
            OPEN_FOLDER => {
                ShellExecuteW(hwnd, wide("open").as_ptr(), wide(folder).as_ptr(), null(), null(), SW_SHOWNORMAL);
            }
            QUIT => {
                Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd));
                // Safe at any moment: unfinished transfers resume next time.
                std::process::exit(0);
            }
            _ => {} // menu closed without a choice
        }
    }

    unsafe fn show_window() {
        let console = GetConsoleWindow();
        if console != 0 {
            ShowWindow(console, SW_RESTORE);
            SetForegroundWindow(console);
        }
    }

    unsafe fn copy_to_clipboard(hwnd: Handle, text: &str) -> bool {
        let units = wide(text);
        let bytes = units.len() * 2;
        // The clipboard needs memory from GlobalAlloc, which it then owns.
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem == 0 {
            return false;
        }
        let dst = GlobalLock(mem) as *mut u16;
        if dst.is_null() {
            GlobalFree(mem);
            return false;
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), dst, units.len());
        GlobalUnlock(mem);
        if OpenClipboard(hwnd) == 0 {
            GlobalFree(mem);
            return false;
        }
        EmptyClipboard();
        let ok = SetClipboardData(CF_UNICODETEXT, mem) != 0;
        CloseClipboard();
        if !ok {
            GlobalFree(mem); // only ours to free if the clipboard didn't take it
        }
        ok
    }

    /// Draw the 32x32 icon in code (no image files to ship): ferry's logo,
    /// an arch of five chunks over a wave (`assets/icon.svg`).
    unsafe fn make_icon(instance: Handle) -> Handle {
        let pixels = super::icon_pixels();
        // The AND mask is the old way of saying "transparent here". All zero
        // means "use the colour data", whose alpha channel does the job.
        let mask = [0u8; 32 * 32 / 8];
        CreateIcon(instance, 32, 32, 1, 32, mask.as_ptr(), pixels.as_ptr())
    }
}

/// The tray icon's pixels: 32x32, blue-green-red-alpha, top row first.
/// Kept outside the Windows-only code so it's unit tested everywhere.
/// (`cfg_attr`: only on other systems, where nothing but the test uses it,
/// tell the compiler that's fine.)
///
/// It's the logo from `assets/icon.svg`, drawn from the same numbers: the
/// logo is designed on a 128-unit grid, and each pixel here asks "what does
/// the logo look like at this spot?"
#[cfg_attr(not(windows), allow(dead_code))]
fn icon_pixels() -> Vec<u8> {
    use std::f32::consts::PI;
    // The five stones, left to right, and the wave, as [blue, green, red].
    const STONES: [[u8; 3]; 5] =
        [[0x5e, 0xc1, 0xff], [0x3d, 0xa5, 0xff], [0x1f, 0x8a, 0xff], [0x1a, 0x6a, 0xff], [0x0c, 0x43, 0xe8]];
    const WAVE: [u8; 3] = [0x8f, 0xc9, 0xff];
    // The arch, in logo units: centre, radii (including the rounded edge),
    // and half the width of the gaps between stones.
    const CX: f32 = 64.0;
    const CY: f32 = 76.0;
    const R_IN: f32 = 24.0;
    const R_OUT: f32 = 51.0;
    const HALF_GAP: f32 = 3.5;

    // What colour is the logo at (x, y) in logo units? `None` = see-through.
    let logo = |x: f32, y: f32| -> Option<[u8; 3]> {
        let (dx, dy) = (x - CX, CY - y); // dy points up
        let r = (dx * dx + dy * dy).sqrt();
        if (R_IN..=R_OUT).contains(&r) && dy >= -3.0 {
            // Angle from the right-hand ground (0) over the top to the left (PI).
            let angle = dy.max(0.0).atan2(dx);
            let stone = ((PI - angle) / (PI / 5.0)).floor().clamp(0.0, 4.0) as usize;
            // A gap is a straight band of equal width along each stone edge.
            let in_gap = (1..5).any(|k| {
                let edge = PI - k as f32 * PI / 5.0;
                (dx * edge.sin() - dy * edge.cos()).abs() < HALF_GAP
            });
            if !in_gap {
                return Some(STONES[stone]);
            }
        }
        // The wave: a sine line 7 units thick from x = 17 to 112.
        let t = (x - 17.0) * PI / 19.0;
        let wave_y = 100.0 - 3.5 * t.sin();
        let slope = 3.5 * PI / 19.0 * t.cos();
        let thick = 3.5 * (1.0 + slope * slope).sqrt(); // keep it equally thick on the slopes
        let near_end = |ex: f32| (x - ex).powi(2) + (y - 100.0).powi(2) <= 3.5 * 3.5; // round ends
        if ((17.0..=112.0).contains(&x) && (y - wave_y).abs() <= thick) || near_end(17.0) || near_end(112.0) {
            return Some(WAVE);
        }
        None
    };

    // Pixel -> logo units: 0.28 pixels per unit, logo centred in the icon.
    const SCALE: f32 = 0.28;
    let mut out = Vec::with_capacity(32 * 32 * 4);
    for py in 0..32 {
        for px in 0..32 {
            // 4x4 samples per pixel: smooth (anti-aliased) edges.
            let (mut hits, mut sum) = (0u32, [0u32; 3]);
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (px as f32 + (sx as f32 + 0.5) / 4.0 - 16.0) / SCALE + 64.0;
                    let y = (py as f32 + (sy as f32 + 0.5) / 4.0 - 16.0) / SCALE + 64.5;
                    if let Some(colour) = logo(x, y) {
                        hits += 1;
                        for c in 0..3 {
                            sum[c] += colour[c] as u32;
                        }
                    }
                }
            }
            // Even fully transparent pixels get a colour (orange): when
            // Windows scales the icon it blends neighbours, and black there
            // would leave a dark rim around the edges.
            let colour = match hits {
                0 => STONES[2],
                n => [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8],
            };
            out.extend_from_slice(&[colour[0], colour[1], colour[2], (hits * 255 / 16) as u8]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_is_the_arch_over_the_wave() {
        let px = super::icon_pixels();
        let at = |x: usize, y: usize| &px[(y * 32 + x) * 4..(y * 32 + x) * 4 + 4];
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(at(0, 0)[3], 0, "corner is see-through");
        assert_eq!(at(16, 17)[3], 0, "under the arch is see-through");
        assert_eq!(at(16, 8), [0x1f, 0x8a, 0xff, 255], "middle stone is orange #ff8a1f");
        assert_eq!(at(4, 13), [0x5e, 0xc1, 0xff, 255], "left stone is amber #ffc15e");
        assert_eq!(at(27, 13), [0x0c, 0x43, 0xe8, 255], "right stone is red-orange #e8430c");
        assert!(at(13, 9)[3] < 255 && at(19, 9)[3] < 255, "gaps between the stones");
        if let Ok(path) = std::env::var("FERRY_DUMP_ICON") {
            std::fs::write(path, &px).unwrap(); // for looking at it
        }
    }
}
