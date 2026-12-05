//! On macOS, the helper carries its own Info.plist (`__TEXT,__info_plist`),
//! as a command-line program must to use the mic in its own name: started
//! responsible for itself on a linked Mac, it is the one macOS asks the
//! person about, and macOS asks only with the plist's reason for the mic.
fn main() {
    println!("cargo:rerun-if-changed=Info.plist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let plist = std::path::Path::new(&dir).join("Info.plist");
    println!(
        "cargo:rustc-link-arg-bin=sonny-voice=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        plist.display()
    );
}
