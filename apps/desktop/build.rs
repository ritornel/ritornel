fn main() -> Result<(), Box<dyn std::error::Error>> {
    ritornel_build::emit()?;
    #[cfg(target_os = "windows")]
    embed_windows_icon()?;
    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(clippy::print_stdout)] // Cargo reads build-script directives from stdout.
fn embed_windows_icon() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    println!("cargo:rerun-if-changed=bundle/icon.rc");
    println!("cargo:rerun-if-changed=bundle/icon.ico");
    embed_resource::compile_for(
        "bundle/icon.rc",
        ["ritornel-gpui"],
        embed_resource::ParamsIncludeDirs(["bundle"]),
    )
    .manifest_required()?;
    Ok(())
}
