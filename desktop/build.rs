fn main() {
    // Naming the app's commands makes each one need a permission of its own:
    // nothing is callable until a capability grants it (see `tray::grant` and
    // `shell::grant`).
    let attributes =
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            "desktop_notify",
            "tray_update",
            "environments",
            "switch_environment",
        ]));
    tauri_build::try_build(attributes).expect("perch-desktop: build script");
}
