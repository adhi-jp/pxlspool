// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    // Select the X11 backend before GTK or the application starts any threads.
    #[cfg(target_os = "linux")]
    {
        std::env::set_var("GDK_BACKEND", "x11");
        // The updater sets these in its own thread, where that can crash a thread that reads the
        // environment.
        for (name, path) in [
            ("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt"),
            ("SSL_CERT_DIR", "/etc/ssl/certs"),
        ] {
            if std::env::var_os(name).is_none() && std::path::Path::new(path).exists() {
                std::env::set_var(name, path);
            }
        }
    }

    pxlspool_lib::run()
}
