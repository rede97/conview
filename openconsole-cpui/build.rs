use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=OPENCONSOLE_CORE_SDK");
    let sdk = PathBuf::from(env::var_os("OPENCONSOLE_CORE_SDK").expect(
        "Build with cargo --config ../openconsole-rs/target/core-sdk/core.toml build --manifest-path openconsole-cpui/Cargo.toml --release",
    ));
    let resource = sdk.join("host.res");
    let manifest = sdk.join("openconsole.exe.manifest");
    for file in [&resource, &manifest] {
        assert!(file.is_file(), "Missing Core SDK file: {}", file.display());
        println!("cargo:rerun-if-changed={}", file.display());
    }
    println!(
        "cargo:rustc-link-arg-bin=openconsole-cpui={}",
        resource.display()
    );
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/LTCG");
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/guard:cf");
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bin=openconsole-cpui=/MANIFESTINPUT:{}",
        manifest.display()
    );
}
