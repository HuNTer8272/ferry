//! `ferry install` / `ferry uninstall`: start ferry by itself when you log
//! in, using each system's own mechanism (no admin rights needed):
//!
//!   Windows  a "Run" entry for the current user, opened minimised
//!   Linux    a systemd user service
//!   macOS    a launchd LaunchAgent
//!
//! The text of each entry is built by plain functions at the bottom, compiled
//! on every system, so the tests check all three formats everywhere.

use std::io;
use std::path::Path;
use std::process::Command;

/// launchd's name for the job.
const LAUNCHD_LABEL: &str = "ferry.agent";

/// Run a helper program and turn a non-zero exit into an error with its output.
#[cfg_attr(not(any(windows, target_os = "linux", target_os = "macos")), allow(dead_code))]
fn run(cmd: &mut Command) -> io::Result<()> {
    let out = cmd.output()?;
    if out.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
    Err(io::Error::other(format!("{} failed: {msg}", cmd.get_program().to_string_lossy())))
}

// ---------------------------------------------------------------- Windows
#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// Register ferry to start at login, and start it now. Returns a message.
#[cfg(windows)]
pub fn install(exe: &Path, args: &[String]) -> io::Result<String> {
    use std::os::windows::process::CommandExt; // adds `raw_arg` to Command
    let cmd_args = windows_start_args(&exe.display().to_string(), args);
    let line = format!("cmd.exe {cmd_args}");
    run(Command::new("reg").args(["add", RUN_KEY, "/v", "ferry", "/t", "REG_SZ", "/d", &line, "/f"]))?;
    // Start it right away with the very same line Windows runs at login.
    // `raw_arg` passes the text unchanged (no extra quoting by Rust). `start`
    // gives ferry a console window of its own, as long as cmd's output isn't
    // redirected (if it is, `start` hands that redirection on to ferry).
    Command::new("cmd.exe").raw_arg(&cmd_args).status()?;
    Ok("ferry will now start (minimised) every time you log in to Windows.\n\
        It's also running now, in its own window."
        .into())
}

/// Returns false if ferry wasn't set to start at login.
#[cfg(windows)]
pub fn uninstall() -> io::Result<bool> {
    let exists = Command::new("reg").args(["query", RUN_KEY, "/v", "ferry"]).output()?.status.success();
    if exists {
        run(Command::new("reg").args(["delete", RUN_KEY, "/v", "ferry", "/f"]))?;
    }
    Ok(exists)
}

// ---------------------------------------------------------------- Linux
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn home() -> io::Result<std::path::PathBuf> {
    std::env::var_os("HOME").map(Into::into).ok_or_else(|| io::Error::other("HOME is not set"))
}

#[cfg(target_os = "linux")]
fn unit_path() -> io::Result<std::path::PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => dir.into(),
        _ => home()?.join(".config"),
    };
    Ok(config.join("systemd").join("user").join("ferry.service"))
}

#[cfg(target_os = "linux")]
pub fn install(exe: &Path, args: &[String]) -> io::Result<String> {
    let path = unit_path()?;
    std::fs::create_dir_all(path.parent().expect("has a parent"))?;
    std::fs::write(&path, systemd_unit(&exe.display().to_string(), args))?;
    run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
    run(Command::new("systemctl").args(["--user", "enable", "--now", "ferry.service"]))?;
    Ok(format!(
        "ferry now runs as a systemd user service and starts when you log in.\n\
         Service file: {}\nSee its output with: journalctl --user -u ferry",
        path.display()
    ))
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> io::Result<bool> {
    let path = unit_path()?;
    if !path.exists() {
        return Ok(false);
    }
    // Stopping may fail if it isn't running; removing the file is what counts.
    let _ = Command::new("systemctl").args(["--user", "disable", "--now", "ferry.service"]).output();
    std::fs::remove_file(&path)?;
    let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).output();
    Ok(true)
}

// ---------------------------------------------------------------- macOS
#[cfg(target_os = "macos")]
fn plist_path() -> io::Result<std::path::PathBuf> {
    Ok(home()?.join("Library").join("LaunchAgents").join(format!("{LAUNCHD_LABEL}.plist")))
}

#[cfg(target_os = "macos")]
pub fn install(exe: &Path, args: &[String]) -> io::Result<String> {
    let path = plist_path()?;
    let log = home()?.join("Library").join("Logs").join("ferry.log");
    std::fs::create_dir_all(path.parent().expect("has a parent"))?;
    std::fs::write(&path, launchd_plist(&exe.display().to_string(), args, &log.display().to_string()))?;
    // Unload an older copy first (fails harmlessly if there is none).
    let _ = Command::new("launchctl").arg("unload").arg(&path).output();
    run(Command::new("launchctl").arg("load").arg("-w").arg(&path))?;
    Ok(format!(
        "ferry now starts when you log in to macOS.\nLaunchAgent: {}\nIts output goes to: {}",
        path.display(),
        log.display()
    ))
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> io::Result<bool> {
    let path = plist_path()?;
    if !path.exists() {
        return Ok(false);
    }
    let _ = Command::new("launchctl").arg("unload").arg("-w").arg(&path).output();
    std::fs::remove_file(&path)?;
    Ok(true)
}

// ---------------------------------------------------------------- others
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn install(_exe: &Path, _args: &[String]) -> io::Result<String> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "starting at login isn't supported on this system yet"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn uninstall() -> io::Result<bool> {
    Ok(false)
}

// ---------------------------------------------------------------- formats
/// Quote one argument the way Windows programs split their command line.
/// Backslashes are literal, except right before a quote, where they must be
/// doubled. That matters for a folder like `D:\`: written as `"D:\"`, the
/// `\"` would read as an escaped quote and swallow the rest of the line.
#[cfg_attr(not(windows), allow(dead_code))]
fn win_quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// What follows `cmd.exe` in the registry Run line: `start /min` opens
/// ferry's own window minimised, so it's out of the way at login but you can
/// still open it to see the link.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_start_args(exe: &str, args: &[String]) -> String {
    let args: Vec<String> = args.iter().map(|a| win_quote(a)).collect();
    format!("/c start \"ferry\" /min {} {}", win_quote(exe), args.join(" "))
}

/// systemd expands `%` specifiers and `$VARIABLES` in ExecStart, so both are
/// doubled; quotes and backslashes are escaped inside the double quotes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn systemd_quote(arg: &str) -> String {
    let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$");
    format!("\"{escaped}\"")
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn systemd_unit(exe: &str, args: &[String]) -> String {
    let cmd: Vec<String> = std::iter::once(exe).chain(args.iter().map(String::as_str)).map(systemd_quote).collect();
    format!(
        "[Unit]\n\
         Description=ferry: resumable phone-to-PC file transfer\n\
         \n\
         [Service]\n\
         ExecStart={}\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        cmd.join(" ")
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// launchd gets the arguments as a list, so no shell quoting is involved.
/// `KeepAlive/SuccessfulExit=false` restarts ferry only if it crashes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn launchd_plist(exe: &str, args: &[String], log: &str) -> String {
    let items: String = std::iter::once(exe)
        .chain(args.iter().map(String::as_str))
        .map(|a| format!("        <string>{}</string>\n", xml_escape(a)))
        .collect();
    let log = xml_escape(log);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{items}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn windows_quoting() {
        assert_eq!(win_quote(r"C:\Program Files\ferry.exe"), r#""C:\Program Files\ferry.exe""#);
        assert_eq!(win_quote(r"D:\"), r#""D:\\""#, "trailing backslash must not escape the quote");
        assert_eq!(win_quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(win_quote(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(
            windows_start_args(r"C:\x\ferry.exe", &args(&["--dir", r"D:\Phone Backup", "--port", "8787"])),
            r#"/c start "ferry" /min "C:\x\ferry.exe" "--dir" "D:\Phone Backup" "--port" "8787""#
        );
    }

    #[test]
    fn systemd_quoting() {
        assert_eq!(systemd_quote("/home/me/50% $HOME"), r#""/home/me/50%% $$HOME""#);
        assert_eq!(systemd_quote(r#"a"b\c"#), r#""a\"b\\c""#);
        let unit = systemd_unit("/usr/bin/ferry", &args(&["--dir", "/home/me/Phone"]));
        assert!(unit.contains("ExecStart=\"/usr/bin/ferry\" \"--dir\" \"/home/me/Phone\"\n"), "{unit}");
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn launchd_escaping() {
        let plist = launchd_plist("/Applications/ferry", &args(&["--dir", "/Users/me/A&B <1>"]), "/tmp/l.log");
        assert!(plist.contains("<string>/Users/me/A&amp;B &lt;1&gt;</string>"), "{plist}");
        assert!(plist.contains("<string>ferry.agent</string>"));
    }
}
