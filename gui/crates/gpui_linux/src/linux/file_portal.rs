//! Caller-scoped lifetime of desktop portal file dialogs.

// Rust guideline compliant 2026-10-07

use std::{
    collections::HashMap,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use ashpd::{
    WindowIdentifier,
    zbus::{
        self,
        zvariant::{OwnedObjectPath, OwnedValue, Value},
    },
};
use futures::{
    StreamExt as _,
    channel::oneshot,
    future::{Either, select},
};
use gpui::PathPromptOptions;
use gpui_util::ResultExt as _;
use smol::Timer;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const REQUEST: &str = "org.freedesktop.portal.Request";
const PORTAL_MISSING: &str =
    "Couldn't open file picker due to missing xdg-desktop-portal implementation.";

/// Names the request object within its sender.
///
/// Every dialog has its own D-Bus connection, so one token cannot collide. Losing that
/// connection also makes the portal dismiss the dialog if the process exits first.
const TOKEN: &str = "vivid_dialog";

/// Separates attempts to close a dialog that its backend has not created yet.
const CLOSE_RETRY: Duration = Duration::from_millis(50);

/// Outlasts the 25 seconds that D-Bus allows for starting a portal backend.
const CLOSE_DEADLINE: Duration = Duration::from_secs(60);

type Options<'a> = HashMap<&'static str, Value<'a>>;

/// Shows an open dialog. Returns `None` once `caller` stops waiting.
pub(super) async fn open<T>(
    options: PathPromptOptions,
    parent: Option<WindowIdentifier>,
    caller: &mut oneshot::Sender<T>,
) -> Option<Result<Option<Vec<PathBuf>>>> {
    let title = if options.directories {
        "Open Folder"
    } else {
        "Open File"
    };
    let mut fields = Options::from([
        ("multiple", options.multiple.into()),
        ("directory", options.directories.into()),
    ]);
    if let Some(label) = &options.prompt {
        fields.insert("accept_label", label.as_str().into());
    }
    present("OpenFile", title, fields, parent, caller).await
}

/// Shows a save dialog. Returns `None` once `caller` stops waiting.
pub(super) async fn save<T>(
    directory: &Path,
    name: Option<&str>,
    parent: Option<WindowIdentifier>,
    caller: &mut oneshot::Sender<T>,
) -> Option<Result<Option<PathBuf>>> {
    // The portal takes the folder as a NUL-terminated byte string.
    let mut folder = directory.as_os_str().as_bytes().to_vec();
    if folder.contains(&0) {
        return Some(Err(anyhow!("The initial folder contains a NUL byte")));
    }
    folder.push(0);
    let mut fields = Options::from([("current_folder", folder.into())]);
    if let Some(name) = name {
        fields.insert("current_name", name.into());
    }
    let selected = present("SaveFile", "Save File", fields, parent, caller).await?;
    Some(selected.map(|paths| paths.and_then(|paths| paths.into_iter().next())))
}

async fn present<T>(
    method: &str,
    title: &str,
    fields: Options<'_>,
    parent: Option<WindowIdentifier>,
    caller: &mut oneshot::Sender<T>,
) -> Option<Result<Option<Vec<PathBuf>>>> {
    let connection = match zbus::Connection::session().await {
        Ok(connection) => connection,
        Err(error) => return Some(Err(error.into())),
    };
    let handle = parent.as_ref().map(ToString::to_string).unwrap_or_default();
    request(&connection, method, &handle, title, fields, caller)
        .await
        .transpose()
}

async fn request<T>(
    connection: &zbus::Connection,
    method: &str,
    parent: &str,
    title: &str,
    mut fields: Options<'_>,
    caller: &mut oneshot::Sender<T>,
) -> Result<Option<Option<Vec<PathBuf>>>> {
    let sender = connection
        .unique_name()
        .context("The session bus did not name this connection")?
        .trim_start_matches(':')
        .replace('.', "_");
    let path = format!("{PORTAL_PATH}/request/{sender}/{TOKEN}");
    let dialog = zbus::Proxy::new(connection, PORTAL, path.as_str(), REQUEST).await?;
    // Listen first. The user may answer before the method reply is processed.
    let mut answers = dialog.receive_signal("Response").await?;
    let chooser = zbus::Proxy::new(connection, PORTAL, PORTAL_PATH, CHOOSER).await?;
    fields.insert("handle_token", TOKEN.into());
    fields.insert("modal", true.into());
    if caller.is_canceled() {
        return Ok(None);
    }
    // Always wait for this reply, even if the caller leaves meanwhile. Until it arrives the
    // request object may not exist, and the portal would refuse to close it.
    let shown: OwnedObjectPath = chooser
        .call(method, &(parent, title, fields))
        .await
        .map_err(missing)?;
    ensure!(
        shown.as_str() == path,
        "The portal returned an unexpected request"
    );
    match select(answers.next(), caller.cancellation()).await {
        Either::Left((answer, _)) => {
            let message = answer.context("The portal closed without answering")?;
            let (status, mut results): (u32, HashMap<String, OwnedValue>) =
                message.body().deserialize()?;
            if status != 0 {
                return Ok(Some(None));
            }
            let uris: Vec<String> = results
                .remove("uris")
                .context("The portal returned no selection")?
                .try_into()?;
            let paths = uris
                .iter()
                .filter_map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
                .collect();
            Ok(Some(Some(paths)))
        }
        Either::Right(_) => {
            dismiss(&dialog, &mut answers).await.log_err();
            Ok(None)
        }
    }
}

/// Closes a dialog that its caller no longer wants.
///
/// The portal answers [`request`] before its backend has necessarily created the dialog. The
/// backend refuses to close a dialog it has not created and would still show it, so this
/// repeats until the backend accepts or the dialog ends by itself.
async fn dismiss(
    dialog: &zbus::Proxy<'_>,
    answers: &mut zbus::proxy::SignalStream<'_>,
) -> Result<()> {
    let end = Instant::now() + CLOSE_DEADLINE;
    while let Err(error) = dialog.call::<_, _, ()>("Close", &()).await {
        if Instant::now() >= end {
            return Err(error).context("The portal kept an abandoned file dialog open");
        }
        if let Either::Left(_) = select(answers.next(), Timer::after(CLOSE_RETRY)).await {
            break;
        }
    }
    Ok(())
}

fn missing(error: zbus::Error) -> anyhow::Error {
    match &error {
        zbus::Error::MethodError(name, ..)
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.UnknownMethod"
            ) =>
        {
            anyhow!(PORTAL_MISSING)
        }
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{executor::block_on, join};
    use std::{
        io::{BufRead as _, BufReader},
        process::{Child, Command, Stdio},
        sync::atomic::{AtomicUsize, Ordering},
    };
    use zbus::{Message, MessageStream, message::Type};

    /// Omits service directories, so the bus cannot activate the installed portal.
    const BUS_CONFIG: &str = r#"<busconfig>
        <type>session</type>
        <listen>unix:tmpdir=/tmp</listen>
        <policy context="default">
            <allow send_destination="*" eavesdrop="true"/>
            <allow eavesdrop="true"/>
            <allow own="*"/>
        </policy>
    </busconfig>"#;

    /// A session bus that no desktop portal can reach.
    struct Bus {
        daemon: Child,
        address: String,
        config: PathBuf,
    }

    impl Bus {
        fn start() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let config = std::env::temp_dir().join(format!(
                "vivid-portal-{}-{}.conf",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&config, BUS_CONFIG).expect("bus configuration");
            let mut daemon = Command::new("dbus-daemon")
                .args(["--nofork", "--print-address", "--config-file"])
                .arg(&config)
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon is installed");
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().expect("piped output"))
                .read_line(&mut address)
                .expect("bus address");
            Self {
                daemon,
                address: address.trim().to_owned(),
                config,
            }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.address.as_str())
                .expect("valid bus address")
                .build()
                .await
                .expect("private bus connection")
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            let _ = std::fs::remove_file(&self.config);
        }
    }

    /// A portal that replies, answers and observes closes only when the test asks.
    struct Portal {
        connection: zbus::Connection,
        calls: MessageStream,
    }

    impl Portal {
        async fn start(bus: &Bus) -> Self {
            let connection = bus.connect().await;
            connection.request_name(PORTAL).await.expect("portal name");
            Self {
                calls: MessageStream::from(&connection),
                connection,
            }
        }

        /// Waits for the next method call and returns its member.
        async fn call(&mut self) -> (String, Message) {
            loop {
                let call = self.calls.next().await.expect("open bus").expect("message");
                if call.message_type() == Type::MethodCall {
                    let member = call.header().member().expect("member").to_string();
                    return (member, call);
                }
            }
        }

        fn path(call: &Message) -> String {
            let header = call.header();
            let sender = header.sender().expect("bus sender");
            format!(
                "{PORTAL_PATH}/request/{}/{TOKEN}",
                sender.trim_start_matches(':').replace('.', "_")
            )
        }

        async fn shown(&self, call: &Message) {
            let path = OwnedObjectPath::try_from(Self::path(call)).expect("request path");
            self.connection
                .reply(&call.header(), &path)
                .await
                .expect("method reply");
        }

        async fn answer(&self, call: &Message, uri: &str) {
            let results = HashMap::from([("uris", Value::from(vec![uri]))]);
            self.connection
                .emit_signal(
                    None::<()>,
                    Self::path(call).as_str(),
                    REQUEST,
                    "Response",
                    &(0_u32, results),
                )
                .await
                .expect("response signal");
        }
    }

    #[test]
    fn a_caller_lost_before_display_dismisses_only_its_dialog() {
        block_on(async {
            let bus = Bus::start();
            let mut portal = Portal::start(&bus).await;
            let (first_bus, peer_bus) = (bus.connect().await, bus.connect().await);
            let (mut first, first_rx) = oneshot::channel::<()>();
            let (mut peer, _peer_rx) = oneshot::channel::<()>();
            let original = request(&first_bus, "OpenFile", "", "", Options::new(), &mut first);
            let survivor = request(&peer_bus, "SaveFile", "", "", Options::new(), &mut peer);
            let desktop = async {
                let calls = HashMap::from([portal.call().await, portal.call().await]);
                let (opening, saving) = (&calls["OpenFile"], &calls["SaveFile"]);
                // The caller leaves while the portal is still creating its dialog.
                drop(first_rx);
                portal.shown(saving).await;
                portal.shown(opening).await;
                // The backend has not created the dialog when the first attempt arrives.
                for created in [false, true] {
                    let (member, close) = portal.call().await;
                    let header = close.header();
                    assert_eq!(member, "Close");
                    assert_eq!(
                        header.path().expect("object path").as_str(),
                        Portal::path(opening)
                    );
                    if created {
                        portal.connection.reply(&header, &()).await
                    } else {
                        let refusal = "org.freedesktop.DBus.Error.UnknownMethod";
                        portal.connection.reply_error(&header, refusal, &"").await
                    }
                    .expect("close reply");
                }
                portal.answer(opening, "file:///retired").await;
                portal.answer(saving, "file:///peer%20choice").await;
            };
            let (original, survivor, ()) = join!(original, survivor, desktop);
            assert_eq!(original.expect("retired request"), None);
            assert_eq!(
                survivor.expect("peer request"),
                Some(Some(vec![PathBuf::from("/peer choice")]))
            );
        });
    }

    #[test]
    fn a_caller_lost_before_the_request_never_reaches_the_portal() {
        block_on(async {
            let bus = Bus::start();
            let mut portal = Portal::start(&bus).await;
            let connection = bus.connect().await;
            let (mut caller, receiver) = oneshot::channel::<()>();
            drop(receiver);
            let lost = request(&connection, "OpenFile", "", "", Options::new(), &mut caller);
            assert_eq!(lost.await.expect("cancelled request"), None);
            // A later call from the same connection is the first one to arrive.
            let marker = connection.call_method(Some(PORTAL), "/", None::<&str>, "Marker", &());
            let received = async {
                let (member, call) = portal.call().await;
                assert_eq!(member, "Marker");
                portal
                    .connection
                    .reply(&call.header(), &())
                    .await
                    .expect("marker reply");
            };
            let (marker, ()) = join!(marker, received);
            marker.expect("marker call");
        });
    }

    #[test]
    fn a_missing_portal_is_reported() {
        block_on(async {
            let bus = Bus::start();
            let connection = bus.connect().await;
            let (mut caller, _receiver) = oneshot::channel::<()>();
            let result =
                request(&connection, "OpenFile", "", "", Options::new(), &mut caller).await;
            assert_eq!(result.expect_err("no portal").to_string(), PORTAL_MISSING);
        });
    }
}
