//! Compiles the macOS Objective-C `LocalAuthentication` user-presence shim
//! when building for macOS.

#[cfg(target_os = "macos")]
use cc::Build;

#[cfg(target_os = "macos")]
#[expect(
    clippy::print_stdout,
    reason = "Cargo build scripts emit rerun and link directives on stdout"
)]
fn main() {
    println!("cargo:rerun-if-changed=objc/local_auth.m");
    Build::new()
        .file("objc/local_auth.m")
        .flag("-fobjc-arc")
        .compile("unixd_mcp_local_auth");
    println!("cargo:rustc-link-lib=framework=LocalAuthentication");
    println!("cargo:rustc-link-lib=framework=Foundation");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
