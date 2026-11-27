//! Run a single binding scenario against a private scripted desktop presenter.

// Rust guideline compliant 2026-10-07
use std::io;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use vivid_sdk::testing::{Fault, ROOT_SECRET_HEX, TestPresenter};

fn main() -> io::Result<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let program = args
        .next()
        .ok_or_else(|| io::Error::other("missing scenario command"))?;
    let presenter = TestPresenter::start_desktop(64, 48)?;
    presenter
        .script()
        .arm(Fault::ResetNextInputGrant { reason: 1 });
    let mut child = Command::new(program)
        .args(args)
        .env("VIVID_CONFORMANCE_INPUT_ENDPOINT", presenter.endpoint())
        .env("VIVID_CONFORMANCE_INPUT_SECRET", ROOT_SECRET_HEX)
        .stdin(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(if status.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "binding scenario deadline",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}
