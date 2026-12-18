fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The iOS Simulator backend is macOS-only; skip protobuf codegen (and the
    // protoc requirement) on other targets so the workspace builds cross-platform.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return Ok(());
    }
    println!("cargo:rerun-if-env-changed=PROTOC");
    // An explicit, non-empty PROTOC wins. Otherwise use the protoc bundled by
    // protoc-bin-vendored (feature `vendored-protoc`, on by default), never one
    // found on this machine: a Homebrew protoc dies when abseil is upgraded
    // under it (protoc 29.3, 1 Dec).
    let explicit = std::env::var_os("PROTOC").filter(|p| !p.is_empty());
    let protoc = match explicit {
        Some(p) => std::path::PathBuf::from(p),
        None => bundled_protoc()?,
    };
    // tonic-build (prost-build) runs whatever PROTOC names. The variable is
    // this build script's own; nothing else in the build reads it.
    std::env::set_var("PROTOC", &protoc);
    tonic_build::configure()
        .build_server(false)
        .compile_protos(&["proto/idb.proto"], &["proto"])?;
    println!("cargo:rerun-if-changed=proto/idb.proto");
    Ok(())
}

#[cfg(feature = "vendored-protoc")]
fn bundled_protoc() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    Ok(protoc_bin_vendored::protoc_bin_path()
        .map_err(|e| format!("no bundled protoc for this host ({e}); set PROTOC"))?)
}

#[cfg(not(feature = "vendored-protoc"))]
fn bundled_protoc() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    Err("built without the `vendored-protoc` feature: set PROTOC to a protoc".into())
}
