fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    println!("cargo:rerun-if-changed=icons/tray.png");
    println!("cargo:rerun-if-changed=icons/tray_win.png");
    #[cfg(feature = "desktop")]
    {
        if std::env::var("CARGO_FEATURE_DESKTOP").is_ok() {
            tauri_build::build();
        }
    }
}
