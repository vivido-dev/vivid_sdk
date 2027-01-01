//! Native ALSA endpoint loss with two private PulseAudio servers.
#![cfg(all(target_os = "linux", feature = "testing"))]

// Rust guideline compliant 2026-10-07
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use vivid_audio_output::{Channel, Limits, Output, testing};

const CHILD: &str = "VIVID_AUDIO_ENDPOINT_TEST_DIRECTORY";
const TEST: &str = "private_endpoint_removal_and_same_id_return_preserve_peer";

fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "timed out waiting for {what}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// One audio server whose only sink is a real-time software clock.
struct Server(Child);

impl Server {
    fn start(directory: &Path, name: &str) -> Self {
        let home = directory.join(name);
        fs::create_dir_all(&home).unwrap();
        let socket = home.join("native");
        let server = Self(
            Command::new("pulseaudio")
                .args(["--daemonize=no", "--exit-idle-time=-1", "-n", "-L"])
                .arg(format!(
                    "module-native-protocol-unix socket={} auth-anonymous=1",
                    socket.display()
                ))
                .arg("-L")
                .arg("module-null-sink sink_name=clock rate=48000 channels=2 norewinds=1")
                .env("HOME", &home)
                .env("PULSE_RUNTIME_PATH", home.join("run"))
                .env("PULSE_STATE_PATH", home.join("state"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("PulseAudio is installed"),
        );
        until("private audio server", || {
            Command::new("pactl")
                .arg("--server")
                .arg(format!("unix:{}", socket.display()))
                .args(["list", "short", "sinks"])
                .output()
                .is_ok_and(|output| output.stdout.windows(5).any(|name| name == b"clock"))
        });
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn open(name: &str) -> io::Result<std::sync::Arc<Output>> {
    let id = format!("alsa:{name}").parse().unwrap();
    testing::open_device(&id, 1, Limits::default(), |_| Ok(()))
}

fn play_silence(output: &Output, channel: &Channel) {
    let format = output.format();
    let samples = usize::from(format.channels) * format.sample_rate as usize / 2;
    let before = output.control().rendered_frames();
    channel.push(&vec![0.0; samples]).unwrap();
    output.start();
    until("native callback progress", || {
        output.control().rendered_frames() > before
    });
}

fn exercise(directory: &Path) {
    let mut affected = Some(Server::start(directory, "affected"));
    let _peer_server = Server::start(directory, "peer");
    let retired = open("affected").unwrap();
    let peer = open("peer").unwrap();
    let retired_channel = retired.channel(1).unwrap();
    let peer_channel = peer.channel(1).unwrap();
    play_silence(&retired, &retired_channel);
    play_silence(&peer, &peer_channel);

    drop(affected.take());
    until("terminal endpoint loss", || {
        retired_channel
            .push(&[0.0; 2])
            .is_err_and(|error| error.kind() == io::ErrorKind::NotConnected)
    });
    assert!(open("affected").is_err(), "an absent endpoint opened");
    play_silence(&peer, &peer_channel);

    affected = Some(Server::start(directory, "affected"));
    let replacement = open("affected").unwrap();
    let replacement_channel = replacement.channel(1).unwrap();
    play_silence(&replacement, &replacement_channel);
    assert!(
        retired_channel.push(&[0.0; 2]).is_err(),
        "a returned endpoint revived the retired output"
    );
    retired.stop();
    play_silence(&replacement, &replacement_channel);
    play_silence(&peer, &peer_channel);
    drop(affected);
}

/// Writes an ALSA configuration that names only the private servers.
///
/// The hook that loads the system's configuration is removed because PipeWire's file there
/// replaces the default PCM.
fn configure(directory: &Path) -> PathBuf {
    let system = fs::read_to_string("/usr/share/alsa/alsa.conf").unwrap();
    let hook = system.find("\n@hooks [").expect("ALSA load hook") + 1;
    let end = hook + system[hook..].find("\n]").expect("ALSA load hook end") + 2;
    let mut text = format!("{}{}\n", &system[..hook], &system[end..]);
    for name in ["affected", "peer"] {
        text += &format!(
            "pcm.{name} {{ type pulse server \"unix:{}\" device \"clock\" \
             hint {{ show on description \"{name}\" }} }}\n",
            directory.join(name).join("native").display()
        );
    }
    text += "pcm.!default { type plug slave.pcm peer }\n";
    let path = directory.join("alsa.conf");
    fs::write(&path, text).unwrap();
    path
}

#[test]
#[ignore = "requires PulseAudio, pactl and the ALSA PulseAudio plugin"]
fn private_endpoint_removal_and_same_id_return_preserve_peer() {
    if let Some(directory) = std::env::var_os(CHILD) {
        exercise(Path::new(&directory));
        return;
    }
    // ALSA reads its configuration once per process, so the exercise needs its own.
    let directory = std::env::temp_dir().join(format!("vivid-alsa-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--ignored", "--nocapture"])
        .env(CHILD, &directory)
        .env("ALSA_CONFIG_PATH", configure(&directory))
        .env_remove("PULSE_SERVER")
        .status();
    fs::remove_dir_all(&directory).unwrap();
    assert!(
        status.unwrap().success(),
        "private endpoint exercise failed"
    );
}
