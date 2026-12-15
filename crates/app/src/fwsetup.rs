use std::path::{Path, PathBuf};
use std::process::Command;

fn run_netsh(args: &[&str]) {
    let mut cmd = Command::new("netsh");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let _ = cmd.status();
}

pub fn run(remove: bool, dir: Option<PathBuf>) {
    let base: PathBuf = dir.unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files\UULite"))
    });

    for name in [
        "UULite-v3",
        "UULite-v3-QUIC",
        "UULite-v3-LAN-Discovery",
        "UULite-v3-EasyTier",
        "UULite-App",
        "UULite-Daemon",
        "UULite-Launcher",
    ] {
        run_netsh(&["advfirewall", "firewall", "delete", "rule", &format!("name={name}")]);
    }
    if remove {
        return;
    }

    let exe = base.join("uulite.exe");
    run_netsh(&[
        "advfirewall",
        "firewall",
        "add",
        "rule",
        "name=UULite-v3-QUIC",
        "dir=in",
        "action=allow",
        &format!("program={}", exe.display()),
        "protocol=UDP",
        "localport=48200",
        "enable=yes",
        "profile=any",
    ]);

    run_netsh(&[
        "advfirewall",
        "firewall",
        "add",
        "rule",
        "name=UULite-v3-LAN-Discovery",
        "dir=in",
        "action=allow",
        &format!("program={}", exe.display()),
        "protocol=UDP",
        "localport=48202",
        "enable=yes",
        "profile=any",
    ]);

    let et = base.join("easytier-core.exe");
    run_netsh(&[
        "advfirewall",
        "firewall",
        "add",
        "rule",
        "name=UULite-v3-EasyTier",
        "dir=in",
        "action=allow",
        &format!("program={}", et.display()),
        "enable=yes",
        "profile=any",
    ]);
}
