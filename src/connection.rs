//! Direct IPC client for Hyprland.
//!
//! Hyprland exposes a Unix domain socket at
//! `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`
//! (falling back to `/run/user/<uid>/hypr` when `XDG_RUNTIME_DIR` is unset).
//! A client connects, writes a single request (no null terminator, no
//! newline), and reads the response until the server closes the connection.
//! JSON queries are prefixed with `j/`.
//!
//! This replaces the former `hyprrust` dependency with a minimal
//! implementation of the same wire protocol, which is also what `hyprctl`
//! speaks.

use crate::domain::{OwnedMonitor, OwnedWorkspace};

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Exposes the necessary fraction of the Hyprland IPC API.
#[cfg_attr(test, mockall::automock)]
pub trait HyprlandClient {
    fn get_monitors(&self) -> Result<Vec<OwnedMonitor>>;
    fn get_workspaces(&self) -> Result<Vec<OwnedWorkspace>>;
    fn go_to_workspace(&self, id: i64) -> Result<()>;
}

/// The exact response Hyprland sends when a command succeeds.
const OK: &str = "ok";

/// Returns true when Hyprland's response indicates success.
fn response_is_ok(response: &str) -> bool {
    response.trim() == OK
}

/// A monitor as reported by the `j/monitors` query. Only the fields
/// hypr-cycle needs are deserialized; Hyprland reports many more.
#[derive(Deserialize)]
struct WireMonitor {
    id: i64,
    name: String,
    focused: bool,
    #[serde(rename = "activeWorkspace")]
    active_workspace: WireWorkspaceRef,
}

/// The active workspace reference embedded in a monitor record.
///
/// Note that Hyprland's `specialWorkspace` object lacks an `id` field on
/// recent versions, which is what broke the old `hyprrust`-based parser
/// ("missing field `id`"). Only `activeWorkspace` is deserialized here.
#[derive(Deserialize)]
struct WireWorkspaceRef {
    id: i64,
}

/// A workspace as reported by the `j/workspaces` query.
#[derive(Deserialize)]
struct WireWorkspace {
    id: i64,
    /// Name of the monitor the workspace is bound to.
    monitor: String,
}

/// Parses the JSON payload of `j/monitors` into owned domain types.
///
/// # Errors
///
/// Returns 'Err' if the payload is not valid JSON or is missing fields.
fn parse_monitors(json: &str) -> Result<Vec<OwnedMonitor>> {
    let monitors: Vec<WireMonitor> =
        serde_json::from_str(json).context("could not parse Hyprland monitor JSON")?;
    Ok(monitors
        .into_iter()
        .map(|m| {
            let name = m.name;
            let active_workspace = OwnedWorkspace::new(m.active_workspace.id, name.clone());
            OwnedMonitor::new(name, m.id, m.focused, active_workspace)
        })
        .collect())
}

/// Parses the JSON payload of `j/workspaces` into owned domain types.
///
/// # Errors
///
/// Returns 'Err' if the payload is not valid JSON or is missing fields.
fn parse_workspaces(json: &str) -> Result<Vec<OwnedWorkspace>> {
    let workspaces: Vec<WireWorkspace> =
        serde_json::from_str(json).context("could not parse Hyprland workspace JSON")?;
    Ok(workspaces
        .into_iter()
        .map(|w| OwnedWorkspace::new(w.id, w.monitor))
        .collect())
}

/// Workspace switch understood by Hyprland >= 0.55, whose Lua-based config
/// manager evaluates dispatch strings as Lua source.
///
/// `hl.dsp.focus({ workspace = <id> })` evaluates to a dispatcher closure;
/// the compositor wraps dispatch requests in `hl.dispatch(...)`, which then
/// executes it. See hypr-cycle issue #6: the old-style `dispatch workspace
/// <id>` string is not valid Lua and fails on these versions.
fn modern_workspace_command(id: i64) -> String {
    format!("dispatch hl.dsp.focus({{ workspace = {id} }})")
}

/// The pre-0.55 hyprlang form of the same command, kept as a fallback for
/// older Hyprland installs (and for 0.55/0.56 still using a hyprlang
/// config file).
fn legacy_workspace_command(id: i64) -> String {
    format!("dispatch workspace {id}")
}

/// Returns `$XDG_RUNTIME_DIR/hypr`, falling back to `/run/user/<uid>/hypr`.
fn runtime_dir() -> PathBuf {
    std::env::var("XDG_RUNTIME_DIR").map_or_else(
        |_| PathBuf::from(format!("/run/user/{}/hypr", unsafe { libc::getuid() })),
        |dir| PathBuf::from(dir).join("hypr"),
    )
}

/// Talks to Hyprland over its Unix IPC socket.
///
/// Every request opens a fresh connection and reads the response to EOF,
/// matching the behavior of `hyprctl` and of the former `hyprrust` adapter.
pub struct RealHyprlandClient {
    socket_path: PathBuf,
}

impl RealHyprlandClient {
    /// Resolves the Hyprland control socket of the current instance.
    ///
    /// # Errors
    ///
    /// Returns 'Err' if `HYPRLAND_INSTANCE_SIGNATURE` is unset, which means
    /// the caller is presumably not running inside Hyprland.
    pub fn new() -> Result<Self> {
        let instance = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .context("HYPRLAND_INSTANCE_SIGNATURE is not set")?;
        Ok(Self {
            socket_path: runtime_dir().join(instance).join(".socket.sock"),
        })
    }

    /// Sends one raw request and returns the full response.
    ///
    /// # Errors
    ///
    /// Returns 'Err' if the socket cannot be reached, the request cannot be
    /// written, or the response cannot be read as UTF-8.
    fn send(&self, request: &str) -> Result<String> {
        let mut stream = UnixStream::connect(&self.socket_path).with_context(|| {
            format!(
                "could not connect to Hyprland at {}",
                self.socket_path.display()
            )
        })?;
        stream
            .write_all(request.as_bytes())
            .context("could not write request to Hyprland socket")?;
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .context("could not read response from Hyprland socket")?;
        Ok(response)
    }
}

impl HyprlandClient for RealHyprlandClient {
    fn get_monitors(&self) -> Result<Vec<OwnedMonitor>> {
        let response = self.send("j/monitors")?;
        parse_monitors(&response)
    }

    fn get_workspaces(&self) -> Result<Vec<OwnedWorkspace>> {
        let response = self.send("j/workspaces")?;
        parse_workspaces(&response)
    }

    fn go_to_workspace(&self, id: i64) -> Result<()> {
        // Try the modern (Lua-era) form first; current Hyprland versions
        // use it exclusively. Older compositors answer "Invalid dispatcher",
        // at which point the hyprlang form is tried. A failed dispatch has
        // no side effects, so the retry is safe.
        let modern = self.send(&modern_workspace_command(id))?;
        if response_is_ok(&modern) {
            return Ok(());
        }

        let legacy = self.send(&legacy_workspace_command(id))?;
        if response_is_ok(&legacy) {
            return Ok(());
        }

        bail!(
            "Hyprland refused to switch to workspace {}: \
             hl.dsp.focus dispatch replied '{}'; workspace dispatch replied '{}'",
            id,
            modern.trim(),
            legacy.trim()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Realistic `j/monitors` payload in the Hyprland 0.57 shape. Note the
    /// `specialWorkspace` object without an `id` field: that is exactly what
    /// made the old hyprrust-based parser fail.
    const MONITORS_JSON: &str = r#"[{
        "id": 1,
        "name": "eDP-1",
        "description": "",
        "make": "",
        "model": "",
        "serial": "",
        "width": 1920,
        "height": 1080,
        "physicalWidth": 0,
        "physicalHeight": 0,
        "refreshRate": 60.00000,
        "x": 0,
        "y": 0,
        "activeWorkspace": {
            "address": "0x55d6ca6f4620",
            "id": 4,
            "type": "normal",
            "name": "4"
        },
        "specialWorkspace": {
            "address": "",
            "type": "",
            "name": ""
        },
        "reserved": [0, 0, 0, 0],
        "scale": 1,
        "transform": 0,
        "focused": true,
        "dpmsStatus": true,
        "vrr": false
    }, {
        "id": 2,
        "name": "HDMI-A-1",
        "activeWorkspace": {
            "address": "0x55d6ca6f4630",
            "id": 2,
            "type": "normal",
            "name": "2"
        },
        "specialWorkspace": {
            "address": "",
            "type": "",
            "name": ""
        },
        "focused": false
    }]"#;

    /// Realistic `j/workspaces` payload in the Hyprland 0.57 shape,
    /// including a hidden special workspace (negative id).
    const WORKSPACES_JSON: &str = r#"[{
        "address": "0x55d6ca6f4620",
        "id": 1,
        "type": "normal",
        "name": "1",
        "monitor": "eDP-1",
        "monitorID": 1,
        "windows": 2,
        "hasfullscreen": false
    }, {
        "address": "0x55d6ca6f4630",
        "id": 2,
        "type": "normal",
        "name": "2",
        "monitor": "eDP-1",
        "monitorID": 1,
        "windows": 0,
        "hasfullscreen": false
    }, {
        "address": "0x55d6ca6f4640",
        "id": -97,
        "type": "special",
        "name": "special",
        "monitor": "eDP-1",
        "monitorID": 1,
        "windows": 1,
        "hasfullscreen": false
    }]"#;

    #[test]
    #[expect(clippy::panic_in_result_fn)]
    fn test_parse_monitors() -> Result<()> {
        let parsed = parse_monitors(MONITORS_JSON)?;
        let expected = vec![
            OwnedMonitor::new(
                "eDP-1".to_string(),
                1,
                true,
                OwnedWorkspace::new(4, "eDP-1".to_string()),
            ),
            OwnedMonitor::new(
                "HDMI-A-1".to_string(),
                2,
                false,
                OwnedWorkspace::new(2, "HDMI-A-1".to_string()),
            ),
        ];
        assert_eq!(parsed, expected);
        Ok(())
    }

    #[test]
    #[expect(clippy::panic_in_result_fn)]
    fn test_parse_workspaces() -> Result<()> {
        let parsed = parse_workspaces(WORKSPACES_JSON)?;
        let expected = vec![
            OwnedWorkspace::new(1, "eDP-1".to_string()),
            OwnedWorkspace::new(2, "eDP-1".to_string()),
            OwnedWorkspace::new(-97, "eDP-1".to_string()),
        ];
        assert_eq!(parsed, expected);
        Ok(())
    }

    #[test]
    fn test_parse_monitors_rejects_incomplete_records() {
        // Missing `activeWorkspace`.
        assert!(parse_monitors(r#"[{"id": 1, "name": "eDP-1", "focused": true}]"#).is_err());
        // Missing `id` inside `activeWorkspace`.
        assert!(parse_monitors(
            r#"[{"id": 1, "name": "eDP-1", "focused": true, "activeWorkspace": {"name": "1"}}]"#
        )
        .is_err());
        // Not JSON at all.
        assert!(parse_monitors("ok").is_err());
    }

    #[test]
    fn test_response_is_ok() {
        assert!(response_is_ok("ok"));
        assert!(response_is_ok("ok\n"));
        assert!(!response_is_ok("error: something went wrong"));
        assert!(!response_is_ok("Invalid dispatcher"));
        assert!(!response_is_ok(""));
    }

    #[test]
    fn test_workspace_command_strings() {
        assert_eq!(
            modern_workspace_command(7),
            "dispatch hl.dsp.focus({ workspace = 7 })"
        );
        assert_eq!(legacy_workspace_command(7), "dispatch workspace 7");
    }
}