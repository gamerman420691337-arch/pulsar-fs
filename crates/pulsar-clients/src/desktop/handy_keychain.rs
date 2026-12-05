//! Stores the Handy connection key in the system keychain (Secret Service via `secret-tool`).
//! The key is never written to a plain file.

use std::io::Write;
use std::process::{Command, Stdio};

const ATTRIBUTES: [&str; 4] = ["application", "pulsar", "item", "handy-connection-key"];

/// The saved connection key, if the keychain has one.
pub(crate) fn load() -> Option<String> {
    let output = Command::new("secret-tool")
        .arg("lookup")
        .args(ATTRIBUTES)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let key = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !key.is_empty()).then_some(key)
}

/// Save the connection key to the keychain.
pub(crate) fn store(key: &str) -> Result<(), String> {
    let mut child = Command::new("secret-tool")
        .args(["store", "--label=Pulsar Handy connection key"])
        .args(ATTRIBUTES)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Could not reach the system keychain (secret-tool is not installed).".to_string())?;
    child
        .stdin
        .take()
        .ok_or_else(|| "Could not reach the system keychain.".to_string())?
        .write_all(key.as_bytes())
        .map_err(|_| "Could not save to the system keychain.".to_string())?;
    let status = child.wait().map_err(|_| "Could not save to the system keychain.".to_string())?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| "The system keychain refused to save the key.".to_string())
}
