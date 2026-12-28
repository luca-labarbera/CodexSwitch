//! Management is limited to the Rust job. Existing service definitions are
//! never unloaded, overwritten or used as fallback commands.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::Command;
const LABEL: &str = "io.github.codexswitch.app";
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
pub fn definition(exe: &Path, port: u16) -> Result<String> {
    ensure!(exe.is_absolute() && port != 0, "invalid service target");
    let bin = xml(exe.to_str().context("invalid executable path")?);
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array><string>{bin}</string><string>background</string><string>{port}</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
<key>ProcessType</key><string>Interactive</string>
<key>LimitLoadToSessionType</key><string>Aqua</string>
</dict></plist>
"#
    ))
}
pub fn command(dir: &Path, action: &str, port: u16) -> Result<Value> {
    let bin = std::env::current_exe()?.canonicalize()?;
    if action == "plan" {
        return Ok(json!({"label":LABEL,"plist":definition(&bin,port)?}));
    }
    ensure!(
        cfg!(target_os = "macos") && crate::catalog::keys::host(dir),
        "system service unavailable in isolated profiles"
    );
    let uid = Command::new("/usr/bin/id").arg("-u").output()?;
    ensure!(uid.status.success(), "cannot determine user");
    let domain = format!(
        "gui/{}",
        String::from_utf8(uid.stdout)?.trim().parse::<u32>()?
    );
    let target = format!("{domain}/{LABEL}");
    let file = std::path::PathBuf::from(std::env::var_os("HOME").context("missing home")?)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"));
    let run = |args: &[&str]| -> Result<bool> {
        Ok(Command::new("/bin/launchctl")
            .args(args)
            .output()?
            .status
            .success())
    };
    let name = file.to_str().context("invalid LaunchAgent path")?;
    match action {
        "install" => {
            ensure!(!file.try_exists()?, "Rust service already installed");
            let test = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
                .context("requested port is already in use")?;
            let data = definition(&bin, port)?;
            std::fs::create_dir_all(file.parent().unwrap())?;
            let mut out = crate::settings::private_file(&file, true)?;
            out.write_all(data.as_bytes())?;
            out.sync_all()?;
            drop(out);
            drop(test);
            if !run(&["bootstrap", &domain, name])? {
                std::fs::remove_file(&file)?;
                anyhow::bail!("launchd refused to load Rust service")
            }
        }
        "stop" => ensure!(run(&["bootout", &target])?, "Rust service not running"),
        "start" => {
            ensure!(file.is_file(), "Rust service not installed");
            if run(&["print", &target])? {
                ensure!(run(&["kickstart", &target])?, "cannot start service")
            } else {
                ensure!(run(&["bootstrap", &domain, name])?, "cannot load service")
            }
        }
        "restart" => ensure!(
            run(&["kickstart", "-k", &target])?,
            "cannot restart service"
        ),
        "status" => {}
        _ => anyhow::bail!("expected plan, install, status, start, stop or restart"),
    }
    Ok(json!({"label":LABEL,"installed":file.is_file(),"loaded":run(&["print",&target])?}))
}
