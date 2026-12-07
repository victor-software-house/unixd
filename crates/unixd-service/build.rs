//! Compiles the macOS Objective-C `SMAppService` shim when building for macOS.

#[cfg(target_os = "macos")]
use cc::Build;

#[cfg(target_os = "macos")]
#[expect(
    clippy::print_stdout,
    reason = "Cargo build scripts emit rerun and link directives on stdout"
)]
fn main() {
    println!("cargo:rerun-if-changed=objc/sm_app_service.m");
    Build::new()
        .file("objc/sm_app_service.m")
        .flag("-fobjc-arc")
        .compile("unixd_sm_app_service");
    println!("cargo:rustc-link-lib=framework=ServiceManagement");
    println!("cargo:rustc-link-lib=framework=Foundation");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
