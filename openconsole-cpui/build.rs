use std::env;

fn main() {
    let resource = env::var("DEP_OPENCONSOLE_CORE_RESOURCE").unwrap();
    let manifest = env::var("DEP_OPENCONSOLE_CORE_MANIFEST").unwrap();
    println!("cargo:rustc-link-arg-bin=openconsole-cpui={resource}");
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/LTCG");
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/guard:cf");
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bin=openconsole-cpui=/MANIFESTINPUT:{manifest}");
}
