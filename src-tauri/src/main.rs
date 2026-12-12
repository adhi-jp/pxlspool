// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    // Select the X11 backend before GTK or the application starts any threads.
    #[cfg(target_os = "linux")]
    std::env::set_var("GDK_BACKEND", "x11");

    pxlspool_lib::run()
}
