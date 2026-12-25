use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/photust.ico");
    println!("cargo:rerun-if-changed=assets/photust.rc");

    #[cfg(target_os = "windows")]
    {
        let ico = Path::new("assets/photust.ico");
        let rc = Path::new("assets/photust.rc");
        if ico.exists() && rc.exists() {
            let out_dir = std::env::var("OUT_DIR").unwrap();
            let obj = Path::new(&out_dir).join("photust_res.o");
            let status = Command::new("windres")
                .args([
                    rc.to_str().unwrap(),
                    "-O",
                    "coff",
                    "-o",
                    obj.to_str().unwrap(),
                ])
                .status();
            if let Ok(st) = status {
                if st.success() {
                    println!("cargo:rustc-link-arg={}", obj.display());
                } else {
                    println!("cargo:warning=windres failed to compile photust.rc");
                }
            }
        }
    }
}
