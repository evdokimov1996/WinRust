//! Windows' "Animation effects" switch (Settings -> Accessibility -> Visual effects), read through
//! SPI_GETCLIENTAREAANIMATION. Every self-drawn WinRust animation follows it, as wintools always did: when it is off,
//! hover and press highlights, slides, fades and the island's spring jump straight to their end state.
//!
//! %ProgramData%\WinRust\no-animations.txt = 1 turns off WinRust's own animations only: Windows' switch also reaches
//! every other program, and browsers hand it to web pages (prefers-reduced-motion), which then scroll differently.
//!
//! The value is cached for about a second, like the language file: painters may ask once per frame and button without
//! a system call each time, and a change in Settings shows up on the next frames.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

static ON: AtomicBool = AtomicBool::new(true);
static READ_AT: AtomicU64 = AtomicU64::new(0);

/// The user turned WinRust's own animations off.
fn off_here(file: Option<&str>) -> bool {
    file.is_some_and(|s| s.trim() == "1")
}

/// Whether to animate: Windows' animation effects are on and ours are not turned off.
pub fn enabled() -> bool {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW};
    let now = unsafe { GetTickCount64() };
    let at = READ_AT.load(Relaxed);
    if at == 0 || now.saturating_sub(at) >= 1000 {
        let mut on = 1i32;
        unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&mut on as *mut i32).cast(), 0) };
        ON.store(on != 0 && !off_here(crate::style::read_file("no-animations.txt").as_deref()), Relaxed);
        READ_AT.store(now, Relaxed);
    }
    ON.load(Relaxed)
}

#[cfg(test)]
#[test]
fn only_a_one_in_the_file_stops_our_animations() {
    assert!(off_here(Some("1")) && off_here(Some("1\r\n")));
    assert!(!off_here(None) && !off_here(Some("0")) && !off_here(Some("")));
}
