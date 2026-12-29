fn main() {
    // Reads tauri.conf.json: the icon and the manifest of the .exe.
    #[cfg(feature = "desktop")]
    tauri_build::build();
}
