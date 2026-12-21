use std::env;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Formats UTC+8 (Asia/Shanghai) compact build tag `YYYYMMDD-HHMM` without external crates.
fn format_build_tag_utc8() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_add(8 * 3600);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    // Howard Hinnant's civil-from-days algorithm (exact Gregorian date from Unix day count).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}")
}

fn main() {
    // Refresh the visible build timestamp for same-version preview updates.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../media/src");
    println!("cargo:rerun-if-changed=assets/uulite.ico");
    println!("cargo:rerun-if-changed=assets/uulite.rc");
    println!("cargo:rerun-if-changed=../../Cargo.toml");

    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "3.2.0".into());
    let build_tag = format_build_tag_utc8();
    println!("cargo:rustc-env=UULITE_BUILD_TAG={build_tag}");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets_dir = manifest_dir.join("assets");
    if !assets_dir.join("uulite.ico").exists() {
        return;
    }

    let parts: Vec<u16> = pkg_ver
        .split('.')
        .filter_map(|p| p.parse::<u16>().ok())
        .collect();
    let maj = *parts.first().unwrap_or(&3);
    let min = *parts.get(1).unwrap_or(&2);
    let pat = *parts.get(2).unwrap_or(&0);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let gen_rc = out_dir.join("uulite_gen.rc");
    let rc_content = format!(
        "1 ICON \"uulite.ico\"\n\
         \n\
         1 VERSIONINFO\n\
         FILEVERSION {maj},{min},{pat},0\n\
         PRODUCTVERSION {maj},{min},{pat},0\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         BEGIN\n\
           BLOCK \"StringFileInfo\"\n\
           BEGIN\n\
             BLOCK \"080404B0\"\n\
             BEGIN\n\
               VALUE \"CompanyName\", \"UU Lite Contributors\"\n\
               VALUE \"FileDescription\", \"UU Lite Remote Desktop\"\n\
               VALUE \"FileVersion\", \"{maj}.{min}.{pat}.0\"\n\
               VALUE \"InternalName\", \"uulite.exe\"\n\
               VALUE \"OriginalFilename\", \"uulite.exe\"\n\
               VALUE \"ProductName\", \"UU Lite Remote\"\n\
               VALUE \"ProductVersion\", \"{pkg_ver} ({build_tag})\"\n\
             END\n\
           END\n\
           BLOCK \"VarFileInfo\"\n\
           BEGIN\n\
             VALUE \"Translation\", 0x0804, 1200\n\
           END\n\
         END\n"
    );
    let _ = std::fs::write(&gen_rc, rc_content);

    // GNU windres passes its arguments through a narrow-character shell on
    // Windows. Compile relative to Cargo's output directory so source paths
    // containing characters such as Chinese characters do not drop the app icon.
    if let Err(err) = std::fs::copy(assets_dir.join("uulite.ico"), out_dir.join("uulite.ico")) {
        println!("cargo:warning=Unable to stage Windows icon: {err}");
        return;
    }
    let obj_file = out_dir.join("uulite_res.o");
    let candidates = ["windres", "x86_64-w64-mingw32-windres"];
    for tool in candidates {
        let status = Command::new(tool)
            .current_dir(&out_dir)
            .args(["-i", "uulite_gen.rc", "-O", "coff", "-o", "uulite_res.o"])
            .status();
        if let Ok(st) = status {
            if st.success() {
                println!("cargo:rustc-link-arg-bin=uulite={}", obj_file.display());
                return;
            }
        }
    }
    println!("cargo:warning=windres not found; uulite.exe will be built without embedded icon resource");
}
