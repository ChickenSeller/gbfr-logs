use std::fs;

use tauri_build::{Attributes, WindowsAttributes};

fn main() {
    println!("cargo:rerun-if-changed=../target/release/hook.dll");

    // The Tauri bundle reads this resource from src-tauri. Copy it for both
    // debug and release builds so an MSI can never silently package a stale
    // hook from an earlier test run.
    if let Err(error) = fs::copy("../target/release/hook.dll", "hook.dll") {
        // A running game keeps the hook it loaded locked, and it cannot take a
        // new one until it restarts anyway. A development build goes on with the
        // old copy; a release build must not package it.
        let release = std::env::var("PROFILE").is_ok_and(|profile| profile == "release");
        if release || error.raw_os_error() != Some(32) {
            panic!("Could not copy the freshly built release hook.dll into the Tauri resources: {error}");
        }
        // A path that never exists makes Cargo run this again next build.
        println!("cargo:rerun-if-changed=hook.dll.pending-copy");
        println!(
            "cargo:warning=hook.dll is in use (the game loaded it); kept the old copy. Close the game and build again to use the new hook."
        );
    }

    if cfg!(debug_assertions) {
        tauri_build::build();
    } else {
        let windows = WindowsAttributes::new().app_manifest(include_str!("manifest.xml"));

        tauri_build::try_build(Attributes::new().windows_attributes(windows))
            .expect("Could not build Tauri app.")
    }
}
