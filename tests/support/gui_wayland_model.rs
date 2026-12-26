//! Native SHM clients with independent opt-in model services.

// Rust guideline compliant 2026-10-07
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    io,
};
use vivid_sdk::{
    gui_host::{
        AppState,
        automation::{Access, Data, Error, Method},
    },
    gui_process::Producer,
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Model {
    version: u8,
    count: u32,
}

#[test]
#[ignore = "launched by the compositor Wayland control/checkpoint check"]
fn native_model_client() {
    let count = Cell::new(0u32);
    let paused = Cell::new(None::<Instant>);
    let oversized = Cell::new(false);
    let process = Producer::with_methods(
        |initial| {
            if let Some(initial) = initial {
                let model: Model = initial.decode()?;
                if model.version != 1 || model.count > 1000 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported model state",
                    ));
                }
                count.set(model.count);
            }
            Ok(())
        },
        &[
            INSPECT,
            Method {
                name: "increment",
                access: Access::Command,
                description: "Increment this window's count",
            },
            Method {
                name: "oversize",
                access: Access::Command,
                description: "Make the next checkpoint exceed the state envelope limit",
            },
            Method {
                name: "pause",
                access: Access::Command,
                description: "Pause model polling for the timeout fixture",
            },
        ],
    )
    .expect("model startup");
    run_window(|window, _| {
        if let Some(process) = &process
            && paused.get().is_none_or(|end| Instant::now() >= end)
        {
            process.poll_with_methods(
                || {
                    if oversized.replace(false) {
                        return AppState::new(json!({"data":"x".repeat(vivid_sdk::gui_host::MAX_CONFIG_BYTES+1)})).map(Some);
                    }
                    AppState::new(json!({"version":1,"count":count.get()})).map(Some)
                },
                |request| {
                    let args = request.data().decode::<serde_json::Value>()?;
                    if args != json!({}) {return Err(Error::InvalidRequest);}
                    match request.method() {
                        "inspect" => (),
                        "increment" => count.set(count.get().saturating_add(1)),
                        "oversize" => oversized.set(true),
                        "pause" => paused.set(Some(Instant::now() + Duration::from_secs(3))),
                        _ => return Err(Error::Unsupported),
                    }
                    let surface = window.surface.as_ref().ok_or(Error::Unavailable)?;
                    Data::new(json!({"count":count.get(), "object":surface.id().protocol_id(), "pid":std::process::id()}))
                },
            );
        }
    });
}

fn run_window(mut poll: impl FnMut(&mut Fixture, &QueueHandle<Fixture>)) {
    let socket = std::env::var_os("WAYLAND_DISPLAY").expect("private display");
    let connection = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    connection.display().get_registry(&handle, ());
    let mut window = Fixture::new();
    while queue.roundtrip(&mut window).is_ok() {
        poll(&mut window, &handle);
        std::thread::sleep(Duration::from_millis(8));
    }
}

const INSPECT: Method = Method {
    name: "inspect",
    access: Access::Query,
    description: "Inspect this window's model",
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    text: String,
    anchor: usize,
    cursor: usize,
}

impl Document {
    fn restore(state: AppState) -> io::Result<Self> {
        let document: Self = state.decode()?;
        if document.version != 1
            || !document.text.is_char_boundary(document.anchor)
            || !document.text.is_char_boundary(document.cursor)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(document)
    }
}

#[test]
fn document_requires_valid_utf8_endpoints_in_either_direction() {
    for (anchor, cursor, valid) in [
        (1, 5, true),
        (5, 1, true),
        (1, 1, true),
        (2, 5, false),
        (1, 3, false),
        (1, 7, false),
    ] {
        let state =
            AppState::new(json!({"version":1, "text":"a😀b", "anchor":anchor, "cursor":cursor}))
                .unwrap();
        assert_eq!(Document::restore(state).is_ok(), valid);
    }
}

#[test]
#[ignore = "launched by the compositor Wayland checkpoint check"]
fn document_client() {
    let document = RefCell::new(Document {
        version: 1,
        text: String::new(),
        anchor: 0,
        cursor: 0,
    });
    let captures = Cell::new(0u64);
    let process = Producer::with_methods(
        |initial| {
            if let Some(state) = initial {
                document.replace(Document::restore(state)?);
            }
            Ok(())
        },
        &[
            INSPECT,
            Method {
                name: "reverse",
                access: Access::Command,
                description: "Reverse the selection direction",
            },
        ],
    )
    .unwrap()
    .expect("document channel");
    run_window(|window, _| {
        process.poll_with_methods(
            || {
                let state = AppState::new(json!(*document.borrow()))?;
                captures.set(captures.get() + 1);
                Ok(Some(state))
            },
            |request| {
                if request.data().decode::<serde_json::Value>()? != json!({}) {
                    return Err(Error::InvalidRequest);
                }
                match request.method() {
                    "inspect" => (),
                    "reverse" => {
                        let Document { anchor, cursor, .. } = &mut *document.borrow_mut();
                        std::mem::swap(anchor, cursor);
                    }
                    _ => return Err(Error::Unsupported),
                }
                let surface = window.surface.as_ref().ok_or(Error::Unavailable)?;
                Data::new(
                    json!({"document": *document.borrow(), "captures":captures.get(),
                    "object":surface.id().protocol_id(), "pid":std::process::id()}),
                )
            },
        );
    });
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Swatch {
    version: u8,
    rgb: [u8; 3],
}

#[test]
#[ignore = "launched by the compositor Wayland checkpoint check"]
fn swatch_client() {
    let rgb = Cell::new([0u8; 3]);
    let refuse = Cell::new(false);
    let process = Producer::with_methods(
        |initial| {
            if let Some(state) = initial {
                let swatch: Swatch = state.decode()?;
                if swatch.version != 1 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                rgb.set(swatch.rgb);
            }
            Ok(())
        },
        &[
            INSPECT,
            Method {
                name: "rotate",
                access: Access::Command,
                description: "Rotate RGB channels",
            },
            Method {
                name: "refuse",
                access: Access::Command,
                description: "Refuse one capture",
            },
        ],
    )
    .unwrap()
    .expect("swatch channel");
    run_window(|window, handle| {
        process.poll_with_methods(
            || {
                if refuse.replace(false) {
                    return Err(io::Error::other("capture refused"));
                }
                AppState::new(json!(Swatch {version:1,rgb:rgb.get()})).map(Some)
            },
            |request| {
                if request.data().decode::<serde_json::Value>()? != json!({}) {
                    return Err(Error::InvalidRequest);
                }
                match request.method() {
                    "inspect" => (),
                    "rotate" => {
                        let [r,g,b] = rgb.get();
                        rgb.set([g,b,r]);
                    }
                    "refuse" => refuse.set(true),
                    _ => return Err(Error::Unsupported),
                }
                let surface = window.surface.as_ref().ok_or(Error::Unavailable)?;
                Data::new(json!({"rgb":rgb.get(),"object":surface.id().protocol_id(),"pid":std::process::id()}))
            }
        );
        let [r, g, b] = rgb.get();
        if window.color != [r, g, b, 255] {
            window.color = [r, g, b, 255];
            if window.configured_once {
                window.draw(handle, false);
            }
        }
    });
}
