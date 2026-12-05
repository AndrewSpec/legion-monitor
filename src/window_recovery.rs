//! Best-effort window position recovery for KDE Plasma 6; no persistent KWin settings.

use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::process::{self, Command};
use std::time::{SystemTime, UNIX_EPOCH};

const SCRIPT: &str = include_str!("keep_on_screen.js");
const SCRIPTING: &str = "org.kde.kwin.Scripting";
const SCRIPTING_PATH: &str = "/Scripting";

pub struct WindowRecovery(String);

impl WindowRecovery {
    pub fn start() -> Option<Self> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok()?;
        if !desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("KDE"))
        {
            return None;
        }

        let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
        let pid = process::id();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        let name = format!("legion-monitor-window-{pid}-{nonce}");
        let dir = std::path::Path::new(&runtime).join(&name);
        let path = dir.join("recover.js");
        let script_path = path.to_str()?;
        DirBuilder::new().mode(0o700).create(&dir).ok()?;

        let recovery = (|| {
            fs::write(&path, format!("const appPid = {pid};\n{SCRIPT}")).ok()?;
            let reply = kwin_call(
                SCRIPTING_PATH,
                SCRIPTING,
                "loadScript",
                &["ss", script_path, &name],
            )?;
            let id = reply.strip_prefix("i ")?.trim().parse::<u32>().ok()?;
            let recovery = Self(name);
            kwin_call(
                &format!("{SCRIPTING_PATH}/Script{id}"),
                "org.kde.kwin.Script",
                "run",
                &[],
            )?;
            Some(recovery)
        })();

        // KWin has read the source by the time run returns.
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
        recovery
    }
}

impl Drop for WindowRecovery {
    fn drop(&mut self) {
        kwin_call(SCRIPTING_PATH, SCRIPTING, "unloadScript", &["s", &self.0]);
    }
}

fn kwin_call(path: &str, interface: &str, method: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("busctl")
        .args([
            "--user",
            "--auto-start=no",
            "--timeout=1s",
            "call",
            "org.kde.KWin",
            path,
            interface,
            method,
        ])
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
