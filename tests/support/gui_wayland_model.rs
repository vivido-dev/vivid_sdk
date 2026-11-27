//! A native SHM app with an independent opt-in model service.

// Rust guideline compliant 2026-10-07
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{cell::Cell, io};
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
            Method {
                name: "inspect",
                access: Access::Query,
                description: "Inspect this window's model",
            },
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
    let socket = std::env::var_os("WAYLAND_DISPLAY").expect("private display");
    let connection = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    connection.display().get_registry(&handle, ());
    let mut window = Fixture::new();
    while queue.roundtrip(&mut window).is_ok() {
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
        std::thread::sleep(Duration::from_millis(8));
    }
}
