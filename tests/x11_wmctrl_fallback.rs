// SPDX-License-Identifier: MIT

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader},
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{
        Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, Window, WindowClass,
    },
    rust_connection::{DefaultStream, RustConnection},
    wrapper::ConnectionExt as _,
    COPY_DEPTH_FROM_PARENT,
};

struct Xvfb(Child);

impl Xvfb {
    fn start() -> Result<(Self, u16)> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_read_timeout(Some(Duration::from_secs(10)))?;
        let server = Self(
            Command::new("Xvfb")
                .args([
                    "-displayfd", "1", "-screen", "0", "800x600x24", "-nolisten", "tcp",
                ])
                .stdout(Stdio::from(OwnedFd::from(writer)))
                .spawn()
                .context("start the Xvfb test display")?,
        );
        let mut display_number = String::new();
        BufReader::new(reader)
            .read_line(&mut display_number)
            .context("wait for Xvfb to announce its display number")?;
        Ok((server, display_number.trim().parse()?))
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        // SAFETY: this unreaped child still owns its PID. SIGTERM lets Xvfb
        // remove the display socket and lock file before it exits.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

struct Fixture {
    conn: RustConnection,
    root: Window,
    _server: Xvfb,
    display: String,
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let (server, display_number) = Xvfb::start()?;
        let socket = UnixStream::connect(format!("/tmp/.X11-unix/X{display_number}"))?;
        let (stream, _) = DefaultStream::from_unix_stream(socket)?;
        let conn = RustConnection::connect_to_stream(stream, 0)?;
        let fixture = Self {
            root: conn.setup().roots[0].root,
            conn,
            _server: server,
            display: format!(":{display_number}"),
            dir: Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("x11-wmctrl-fallback-{}", getrandom::u64()?)),
        };
        fs::create_dir_all(&fixture.dir)?;
        let wmctrl = fixture.dir.join("wmctrl");
        // Model an actual signal without depending on a particular wmctrl build.
        // An ordinary exit with the shell's conventional SIGTERM status is distinct.
        fs::write(
            &wmctrl,
            r#"#!/bin/sh
test "$*" = '-l -p -G -x' || exit 64
if [ "$CUL_TEST_WMCTRL" = 'exit' ]; then
    echo 'ordinary wmctrl listing failure' >&2
    exit 143
fi
kill -TERM "$$"
"#,
        )?;
        fs::set_permissions(wmctrl, fs::Permissions::from_mode(0o755))?;
        Ok(fixture)
    }

    fn atom(&self, name: &[u8]) -> Result<Atom> {
        Ok(self.conn.intern_atom(false, name)?.reply()?.atom)
    }

    fn window(&self, parent: Window, x: i16, y: i16, width: u16, height: u16) -> Result<Window> {
        let id = self.conn.generate_id()?;
        self.conn
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                id,
                parent,
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )?
            .check()?;
        self.conn.map_window(id)?.check()?;
        Ok(id)
    }

    fn root_windows(&self, property: &[u8], ids: &[Window]) -> Result<()> {
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.root,
                self.atom(property)?,
                AtomEnum::WINDOW,
                ids,
            )?
            .check()?;
        Ok(())
    }

    fn text(
        &self,
        window: Window,
        property: impl Into<Atom>,
        kind: impl Into<Atom>,
        text: &[u8],
    ) -> Result<()> {
        self.conn
            .change_property8(PropMode::REPLACE, window, property, kind, text)?
            .check()?;
        Ok(())
    }

    fn cardinal(&self, window: Window, property: &[u8], value: u32) -> Result<()> {
        self.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                self.atom(property)?,
                AtomEnum::CARDINAL,
                &[value],
            )?
            .check()?;
        Ok(())
    }

    async fn run(&self, subcommand: &str, wmctrl_mode: &str) -> Result<Value> {
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_computer-use-linux"))
                .arg(subcommand)
                .env_clear()
                .env("PATH", &self.dir)
                .env("HOME", &self.dir)
                .env("XDG_RUNTIME_DIR", &self.dir)
                .env("XDG_CACHE_HOME", &self.dir)
                .env("XDG_SESSION_TYPE", "x11")
                .env("XDG_CURRENT_DESKTOP", "Xvfb")
                .env("XDG_SESSION_DESKTOP", "Xvfb")
                .env("DESKTOP_SESSION", "Xvfb")
                .env("DISPLAY", &self.display)
                .env("XAUTHORITY", self.dir.join("no-xauthority"))
                .env("HYPRLAND_INSTANCE_SIGNATURE", "x11-wmctrl-fixture")
                .env("NIRI_SOCKET", self.dir.join("no-niri"))
                .env("UMBRIEL_SOCKET", self.dir.join("no-umbriel"))
                .env("YDOTOOL_SOCKET", self.dir.join("no-ydotool"))
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={}", self.dir.join("no-bus").display()),
                )
                .env("CUL_TEST_WMCTRL", wmctrl_mode)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .with_context(|| format!("the {subcommand} command timed out"))??;
        ensure!(
            output.status.success(),
            "{subcommand} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout)
            .with_context(|| format!("{subcommand} did not return a JSON report"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn wmctrl_signal_recovers_x11_listing_and_focus() -> Result<()> {
    let x11 = Fixture::new()?;
    let frame = x11.window(x11.root, 90, 70, 340, 230)?;
    let client = x11.window(frame, 7, 11, 320, 200)?;
    let legacy = x11.window(x11.root, -12, 37, 160, 100)?;
    let stale = x11.window(x11.root, 1, 1, 10, 10)?;
    x11.conn.destroy_window(stale)?.check()?;

    // Only the sibling has WM_CLIENT_MACHINE. The framed client models issue #1.
    x11.text(legacy, AtomEnum::WM_CLIENT_MACHINE, AtomEnum::STRING, b"fixture")?;
    let name = x11.atom(b"_NET_WM_NAME")?;
    let utf8 = x11.atom(b"UTF8_STRING")?;
    x11.text(client, name, utf8, "Window λ".as_bytes())?;
    x11.text(client, AtomEnum::WM_NAME, AtomEnum::STRING, b"Older name")?;
    x11.text(client, AtomEnum::WM_CLASS, AtomEnum::STRING, b"fixture\0FixtureApp\0")?;
    x11.cardinal(client, b"_NET_WM_PID", std::process::id())?;
    x11.cardinal(client, b"_NET_WM_DESKTOP", 2)?;
    x11.text(legacy, name, utf8, b"\xff")?;
    x11.text(legacy, AtomEnum::WM_NAME, AtomEnum::STRING, b"Caf\xe9")?;
    x11.cardinal(legacy, b"_NET_WM_DESKTOP", u32::MAX)?;
    x11.root_windows(b"_NET_CLIENT_LIST", &[legacy, stale, client])?;
    x11.root_windows(b"_NET_ACTIVE_WINDOW", &[client])?;

    let listing = x11.run("windows", "signal").await?;
    assert_eq!(listing["backend"], "x11", "{listing}");
    assert!(listing["error"].is_null(), "{listing}");
    let windows = listing["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{listing}");
    let by_id = |id| {
        windows
            .iter()
            .find(|window| window["window_id"] == id)
            .unwrap()
    };
    let window = by_id(client);
    assert_eq!(window["title"], "Window λ");
    assert_eq!(window["app_id"], "fixture");
    assert_eq!(window["wm_class"], "FixtureApp");
    assert_eq!(window["pid"], std::process::id());
    assert_eq!(window["workspace"], 2);
    assert_eq!(window["focused"], true);
    assert_eq!(
        window["bounds"],
        json!({"x": 97, "y": 81, "width": 320, "height": 200})
    );
    let window = by_id(legacy);
    assert_eq!(window["title"], "Café");
    assert_eq!(window["app_id"], Value::Null);
    assert_eq!(window["pid"], Value::Null);
    assert_eq!(window["workspace"], Value::Null);
    assert_eq!(window["focused"], false);
    assert_eq!(
        window["bounds"],
        json!({"x": -12, "y": 37, "width": 160, "height": 100})
    );

    let doctor = x11.run("doctor", "signal").await?;
    let windowing = &doctor["windowing"];
    assert_eq!(windowing["backends"]["x11"]["ok"], true, "{windowing}");
    assert_eq!(windowing["can_list_windows"], true, "{windowing}");
    assert_eq!(windowing["can_focus_windows"], true, "{windowing}");

    x11.conn
        .delete_property(x11.root, x11.atom(b"_NET_ACTIVE_WINDOW")?)?
        .check()?;
    let listing = x11.run("windows", "signal").await?;
    assert_eq!(listing["backend"], "x11", "{listing}");
    let windows = listing["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{listing}");
    assert!(
        windows
            .iter()
            .all(|window| window["focused"].as_bool() == Some(false)),
        "{listing}"
    );
    let doctor = x11.run("doctor", "signal").await?;
    let windowing = &doctor["windowing"];
    assert_eq!(windowing["can_list_windows"], true, "{windowing}");
    assert_eq!(windowing["can_focus_windows"], false, "{windowing}");
    Ok(())
}

#[tokio::test]
async fn ordinary_wmctrl_failure_and_invalid_native_client_list_are_reported() -> Result<()> {
    let x11 = Fixture::new()?;
    let client = x11.window(x11.root, 20, 30, 100, 120)?;
    x11.root_windows(b"_NET_CLIENT_LIST", &[client])?;

    let listing = x11.run("windows", "exit").await?;
    assert_eq!(listing["backend"], "unavailable", "{listing}");
    assert_eq!(listing["windows"], json!([]));
    assert!(
        listing["error"]
            .as_str()
            .unwrap()
            .contains("ordinary wmctrl listing failure"),
        "{listing}"
    );

    x11.cardinal(x11.root, b"_NET_CLIENT_LIST", client)?;
    let listing = x11.run("windows", "signal").await?;
    assert_eq!(listing["backend"], "unavailable", "{listing}");
    assert_eq!(listing["windows"], json!([]));
    assert!(
        listing["error"].as_str().unwrap().contains("_NET_CLIENT_LIST"),
        "{listing}"
    );
    let doctor = x11.run("doctor", "signal").await?;
    let windowing = &doctor["windowing"];
    assert_eq!(windowing["backends"]["x11"]["ok"], false, "{windowing}");
    assert_eq!(windowing["can_list_windows"], false, "{windowing}");
    Ok(())
}
