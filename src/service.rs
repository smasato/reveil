//! Render the user LaunchAgent definition for the foreground daemon.
//!
//! The plist is produced as a string so the CLI can print it to stdout. This
//! module never writes files and never registers anything with launchd: where
//! the definition lives is the user's dotfiles setup, not reveil's.

use crate::paths::Paths;
use eyre::{Result, eyre};
use std::fmt::Write as _;
use std::path::Path;

/// Stable launchd label for the user agent.
pub const LABEL: &str = "com.github.smasato.reveil";

/// Render the complete user LaunchAgent plist.
///
/// The service runs `reveil daemon run` in the foreground at login and
/// restarts it only when it exits unsuccessfully. `binary` must be absolute;
/// every interpolated value is XML-escaped.
pub fn render(binary: &Path, paths: &Paths) -> Result<String> {
    if !binary.is_absolute() {
        return Err(eyre!(
            "program path must be absolute, got {}",
            binary.display()
        ));
    }
    let mut xml = String::with_capacity(2048);
    writeln!(xml, r#"<?xml version="1.0" encoding="UTF-8"?>"#).unwrap();
    writeln!(xml, r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#).unwrap();
    writeln!(xml, r#"<plist version="1.0">"#).unwrap();
    writeln!(xml, "<dict>").unwrap();
    entry(&mut xml, "Label", |xml| {
        line(xml, 2, &format!("<string>{}</string>", escape(LABEL)));
    });
    entry(&mut xml, "ProgramArguments", |xml| {
        line(xml, 2, "<array>");
        for argument in arguments(binary, paths) {
            line(xml, 3, &format!("<string>{}</string>", escape(&argument)));
        }
        line(xml, 2, "</array>");
    });
    if let Some(path) = std::env::var_os("PATH").and_then(|v| v.into_string().ok())
        && !path.is_empty()
    {
        entry(&mut xml, "EnvironmentVariables", |xml| {
            line(xml, 2, "<dict>");
            line(xml, 3, "<key>PATH</key>");
            line(xml, 3, &format!("<string>{}</string>", escape(&path)));
            line(xml, 2, "</dict>");
        });
    }
    entry(&mut xml, "RunAtLoad", |xml| line(xml, 2, "<true/>"));
    entry(&mut xml, "KeepAlive", |xml| {
        line(xml, 2, "<dict>");
        line(xml, 3, "<key>SuccessfulExit</key>");
        line(xml, 3, "<false/>");
        line(xml, 2, "</dict>");
    });
    entry(&mut xml, "ThrottleInterval", |xml| {
        line(xml, 2, "<integer>10</integer>")
    });
    writeln!(xml, "</dict>").unwrap();
    writeln!(xml, "</plist>").unwrap();
    Ok(xml)
}

fn arguments(binary: &Path, paths: &Paths) -> Vec<String> {
    vec![
        binary.to_string_lossy().into_owned(),
        "daemon".to_string(),
        "run".to_string(),
        "--config".to_string(),
        paths.config.to_string_lossy().into_owned(),
        "--state-dir".to_string(),
        paths.state_dir.to_string_lossy().into_owned(),
    ]
}

fn entry(xml: &mut String, key: &str, value: impl FnOnce(&mut String)) {
    line(xml, 1, &format!("<key>{key}</key>"));
    value(xml);
}

fn line(xml: &mut String, depth: usize, text: &str) {
    for _ in 0..depth {
        xml.push_str("    ");
    }
    xml.push_str(text);
    xml.push('\n');
}

/// Escape `&<>'"` for plist string content.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn paths() -> Paths {
        Paths {
            config: PathBuf::from("/Users/test/Library/Application Support/reveil/config.toml"),
            state_dir: PathBuf::from("/Users/test/.local/state/reveil"),
            socket: PathBuf::from("/Users/test/.local/state/reveil/daemon.sock"),
            database: PathBuf::from("/Users/test/.local/state/reveil/state.sqlite3"),
            runs_dir: PathBuf::from("/Users/test/.local/state/reveil/runs"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_parser_preserves_paths_containing_xml_metacharacters() {
        let mut paths = paths();
        paths.config = PathBuf::from("/tmp/a&b\"c<d>'e/config.toml");
        paths.state_dir = PathBuf::from("/tmp/x<y>");
        let binary = Path::new("/opt/bin/re&veil");
        let xml = render(binary, &paths).unwrap();
        let mut child = std::process::Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-", "--", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), xml.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let plist: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let arguments = plist["ProgramArguments"].as_array().unwrap();
        assert_eq!(arguments[0], binary.to_str().unwrap());
        assert!(
            arguments
                .iter()
                .any(|argument| argument == paths.config.to_str().unwrap())
        );
        assert!(
            arguments
                .iter()
                .any(|argument| argument == paths.state_dir.to_str().unwrap())
        );
    }

    #[test]
    fn rejects_relative_binary() {
        assert!(render(Path::new("reveil"), &paths()).is_err());
    }
}
