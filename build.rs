use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/nulkast.rc");
    println!("cargo:rerun-if-changed=assets/nulkast.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_env == "gnu" {
        let out_obj = out_dir.join("nulkast_res.o");
        let windres = env::var("WINDRES").unwrap_or_else(|_| "x86_64-w64-mingw32-windres".into());
        let status = Command::new(&windres)
            .args(["assets/nulkast.rc", "-O", "coff", "-o"])
            .arg(&out_obj)
            .status()
            .or_else(|_| {
                Command::new("windres")
                    .args(["assets/nulkast.rc", "-O", "coff", "-o"])
                    .arg(&out_obj)
                    .status()
            })
            .expect("Failed to execute windres for assets/nulkast.rc");

        assert!(
            status.success(),
            "windres failed with status {status} while compiling assets/nulkast.rc"
        );
        println!("cargo:rustc-link-arg-bins={}", out_obj.display());
    } else if target_env == "msvc" {
        let out_res = out_dir.join("nulkast.res");
        match Command::new("rc.exe")
            .args(["/nologo", "/fo"])
            .arg(&out_res)
            .arg("assets/nulkast.rc")
            .status()
        {
            Ok(status) if status.success() => {
                println!("cargo:rustc-link-arg-bins={}", out_res.display());
            }
            Ok(status) => {
                println!(
                    "cargo:warning=rc.exe exited with {status}; skipping PE icon resource (runtime window icon still active)"
                );
            }
            Err(_) => {
                println!(
                    "cargo:warning=rc.exe not found in PATH; skipping PE icon resource (runtime window icon still active)"
                );
            }
        }
    }
}
