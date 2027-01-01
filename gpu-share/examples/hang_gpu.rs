//! Hangs one GPU on purpose, so that other programs can be checked against a real reset.
//!
//! On amdgpu this stalls every program on the card until the kernel resets its graphics ring.
//! Name the render node, for example `130` for `/dev/dri/renderD130`. Build with
//! `--features test-util`.

// Rust guideline compliant 2026-10-07
#[cfg(all(target_os = "linux", feature = "test-util"))]
fn main() -> std::io::Result<()> {
    use std::{io, time::Instant};
    use vivid_gpu_share::dmabuf::client::testing::Producer;

    let minor = std::env::args()
        .nth(1)
        .and_then(|minor| minor.parse().ok())
        .ok_or_else(|| io::Error::other("name the minor number of a render node"))?;
    let producer = Producer::open(libc::makedev(226, minor))?;
    let started = Instant::now();
    let outcome = match producer.hang()? {
        Ok(()) => "ended without an error".to_owned(),
        Err(error) => error.to_string(),
    };
    println!("{:.2} s: {outcome}", started.elapsed().as_secs_f32());
    Ok(())
}

#[cfg(not(all(target_os = "linux", feature = "test-util")))]
fn main() {
    eprintln!("hang_gpu needs Linux and --features test-util");
}
