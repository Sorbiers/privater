fn main() {
    // Media Foundation DLLs are absent on Windows N/KN editions without the
    // Media Feature Pack. Delay-load them so the executables still start there;
    // `mediafoundation::available()` checks for them before any call.
    let windows_msvc = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows_msvc {
        for dll in ["mfplat.dll", "mfreadwrite.dll"] {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
        println!("cargo:rustc-link-arg=delayimp.lib");
        // decrypt_files uses no Media Foundation; its unused /DELAYLOAD is harmless.
        println!("cargo:rustc-link-arg=/IGNORE:4199");
    }
}
