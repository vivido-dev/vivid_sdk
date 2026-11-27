//! Installed text-input-v1 client on two separately owned Wayland displays.

// Rust guideline compliant 2026-10-07
use super::*;
use vivid_sdk::gui_wayland::{TextEdit, TextInputState};

fn editor() -> (WaylandHost, Client, tempfile::NamedTempFile) {
    let trace = tempfile::NamedTempFile::new().unwrap();
    let (_, channel) = vivid_sdk::gui_host::clipboard::Host::with_file_lists(false);
    let mut host = WaylandHost::with_clipboard(600, 400, channel).unwrap();
    host.set_active(true);
    let child = Client(
        Command::new("weston-editor")
            .env("WAYLAND_DEBUG", "client")
            .env("XDG_CACHE_HOME", host.runtime_directory())
            .env("WAYLAND_DISPLAY", host.socket_path())
            .env("XDG_RUNTIME_DIR", host.runtime_directory())
            .stdout(Stdio::null())
            .stderr(Stdio::from(trace.reopen().unwrap()))
            .spawn()
            .unwrap(),
    );
    let frame = next(&mut host);
    present(&mut host, &frame);
    for event in [
        Input::Motion { x: 110., y: 110. },
        Input::Button {
            code: 272,
            pressed: true,
        },
        Input::Button {
            code: 272,
            pressed: false,
        },
    ] {
        assert!(host.input(frame.target, event).unwrap());
    }
    (host, child, trace)
}

// Only these two fresh fixture clients are traced. Never inspect a desktop user's inputs.
fn event(host: &mut WaylandHost, trace: &tempfile::NamedTempFile, method: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(host, &frame);
        }
        for line in std::fs::read_to_string(trace.path()).unwrap().lines() {
            if let Some((_, tail)) = line.split_once("zwp_text_input_v1#")
                && let Some((id, arguments)) = tail.split_once('.')
                && arguments.starts_with(method)
            {
                return id.to_owned();
            }
        }
        assert!(Instant::now() < deadline, "Weston did not receive {method}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn context(host: &mut WaylandHost, expected: impl Fn(&str) -> bool) -> TextInputState {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(host, &frame);
        }
        if let Some(state) = host.text_input()
            && state.context.as_ref().is_some_and(|s| expected(&s.text))
        {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "Weston did not report the expected editor context"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires an installed Weston 14 weston-editor executable"]
fn weston_editor_composes_and_preserves_a_same_id_peer() {
    let (mut host, owner, trace) = editor();
    let (mut peer, _peer, peer_trace) = editor();
    let original = context(&mut host, |_| true);
    let untouched = context(&mut peer, |_| true);
    assert_eq!(
        event(&mut host, &trace, "activate("),
        event(&mut peer, &peer_trace, "activate(")
    );
    assert!(
        !peer
            .text_edit(original.target, TextEdit::default())
            .unwrap()
    );
    assert!(
        host.text_edit(
            original.target,
            TextEdit {
                preedit: Some(("候補".into(), Some(0..3))),
                ..TextEdit::default()
            }
        )
        .unwrap()
    );
    event(&mut host, &trace, "preedit_styling(");
    event(&mut host, &trace, "preedit_string(");
    assert!(
        host.text_edit(
            original.target,
            TextEdit {
                commit: Some("café好".into()),
                ..TextEdit::default()
            }
        )
        .unwrap()
    );
    let committed = context(&mut host, |s| s.contains("café好"));
    assert!(host.resource_usage().unwrap().decoded_surface_bytes > 0);
    assert!(host.resource_usage().unwrap().surrounding_text_bytes >= "café好".len());
    assert!(
        !host
            .text_edit(
                original.target,
                TextEdit {
                    replacement: Some(0..0),
                    ..TextEdit::default()
                }
            )
            .unwrap()
    );
    assert!(
        host.text_edit(
            committed.target,
            TextEdit {
                preedit: Some(("x".repeat(vivid_sdk::gui_wayland::MAX_IME_BYTES + 1), None)),
                ..TextEdit::default()
            }
        )
        .is_err()
    );
    let contents = &committed.context.as_ref().unwrap().text;
    let start = contents.find("café好").unwrap();
    assert!(
        host.text_edit(
            committed.target,
            TextEdit {
                replacement: Some(start..start + "café好".len()),
                commit: Some("改".into()),
                ..TextEdit::default()
            }
        )
        .unwrap()
    );
    let replaced = context(&mut host, |s| s.contains('改') && !s.contains("café好"));
    assert!(
        host.text_edit(
            replaced.target,
            TextEdit {
                preedit: Some(("消".into(), None)),
                ..TextEdit::default()
            }
        )
        .unwrap()
    );
    host.set_active(false);
    assert!(host.text_input().is_none());
    assert_eq!(host.resource_usage().unwrap().surrounding_text_bytes, 0);
    assert!(
        !host
            .text_edit(replaced.target, TextEdit::default())
            .unwrap()
    );
    event(&mut host, &trace, "leave()");
    drop(owner);
    drop(host);
    assert_eq!(peer.text_input().unwrap().context, untouched.context);
    assert!(
        peer.text_edit(
            untouched.target,
            TextEdit {
                commit: Some("peer好".into()),
                ..TextEdit::default()
            }
        )
        .unwrap()
    );
    context(&mut peer, |s| s.contains("peer好"));
}
