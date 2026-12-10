fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let mut resource = winres::WindowsResource::new();
    let app_name = env!("CARGO_PKG_DESCRIPTION");
    resource
        .set_icon("assets/icon.ico")
        .set("ProductName", app_name)
        .set("FileDescription", app_name);

    #[cfg(target_os = "macos")]
    compile_from_macos(&resource);
    #[cfg(not(target_os = "macos"))]
    resource
        .compile()
        .expect("compile Windows application icon");
}

#[cfg(target_os = "macos")]
fn compile_from_macos(resource: &winres::WindowsResource) {
    use std::{env, path::PathBuf, process::Command};

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let script = out.join("app.rc");
    let compiled = out.join("app.res");
    resource
        .write_resource_file(&script)
        .expect("write Windows application resources");
    let status = Command::new("x86_64-w64-mingw32-windres")
        .args(["--output-format=res", "--input"])
        .arg(&script)
        .arg("--output")
        .arg(&compiled)
        .status()
        .expect("launch Windows resource compiler");
    assert!(status.success(), "compile Windows application resources");
    println!("cargo:rustc-link-arg={}", compiled.display());
}
