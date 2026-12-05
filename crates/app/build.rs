//! Windows build extras:
//! - an application manifest asking for Common Controls v6, so the main
//!   window's controls use the current Windows look;
//! - the app icon and version information (`khraycorder.rc`);
//! - DLL-loading hardening.

fn main() {
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if msvc {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
        // Load imported DLLs (Media Foundation, D3D, ...) from System32 only,
        // never from the exe's folder: a fake DLL dropped next to the exe
        // (e.g. in Downloads) can't be loaded instead. Windows 10 1607+.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let v = |k| std::env::var(k).unwrap_or_else(|_| "0".into());
        let (major, minor, patch) = (
            v("CARGO_PKG_VERSION_MAJOR"),
            v("CARGO_PKG_VERSION_MINOR"),
            v("CARGO_PKG_VERSION_PATCH"),
        );
        let string = format!("KC_VER_STRING=\"{major}.{minor}.{patch}\"");
        let macros = [
            format!("KC_VER_MAJOR={major}"),
            format!("KC_VER_MINOR={minor}"),
            format!("KC_VER_PATCH={patch}"),
            string,
        ];
        embed_resource::compile("khraycorder.rc", &macros)
            .manifest_optional()
            .expect("compiling khraycorder.rc (needs the Windows SDK's rc.exe)");
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=khraycorder.rc");
    println!("cargo:rerun-if-changed=../../assets/icons/app.ico");
}
