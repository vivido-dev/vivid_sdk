//! Native qualification of client DMA-BUF import. Run with `--features test-util -- --ignored`
//! on a Vulkan driver that exposes its DRM render node.
#![cfg(all(target_os = "linux", feature = "test-util"))]

use std::io;
use vivid_gpu_share::dmabuf::client::{
    ClientBuffer, ClientFormat, ClientPlane, Importer, Region, fourcc, testing::Producer,
    writers_done,
};

fn modifiers(importer: &Importer, code: u32) -> Vec<u64> {
    importer
        .formats()
        .iter()
        .filter(|format| format.fourcc == code)
        .map(|format| format.modifier)
        .collect()
}

fn full(width: u32, height: u32) -> Region {
    Region {
        x: 0,
        y: 0,
        width,
        height,
    }
}

fn read(importer: &mut Importer, buffer: &ClientBuffer<'_>, region: Region) -> Vec<u8> {
    let image = importer.import(buffer).unwrap();
    let mut out = Vec::new();
    importer.read(&image, region, &mut out).unwrap();
    out
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn tiled_client_buffers_read_back_exact_regions_after_their_write_fence() {
    let mut importer = Importer::open(None).unwrap();
    let node = importer.render_node();
    eprintln!(
        "render node {}:{}, {} formats",
        libc::major(node),
        libc::minor(node),
        importer.formats().len()
    );
    for format in importer.formats() {
        eprintln!("  {:08x} modifier {:#018x}", format.fourcc, format.modifier);
    }
    let producer = Producer::open(node).unwrap();
    for (code, alpha) in [(fourcc::ARGB8888, 200), (fourcc::XBGR8888, 255)] {
        let candidates = modifiers(&importer, code);
        assert!(!candidates.is_empty(), "{code:08x} is not importable");
        let buffer = producer.allocate(64, 48, code, &candidates).unwrap();
        eprintln!(
            "{code:08x}: producer chose modifier {:#018x}, offset {}, stride {}",
            buffer.modifier, buffer.offset, buffer.stride
        );
        producer
            .write(&buffer, full(64, 48), [255, 0, 0, alpha])
            .unwrap();
        producer
            .write(
                &buffer,
                Region {
                    x: 8,
                    y: 4,
                    width: 16,
                    height: 12,
                },
                [0, 255, 0, alpha],
            )
            .unwrap();
        let pixels = read(&mut importer, &buffer.describe(), full(64, 48));
        assert_eq!(pixels.len(), 64 * 48 * 4);
        let at = |x: usize, y: usize| &pixels[(y * 64 + x) * 4..][..4];
        assert_eq!(at(0, 0), [255, 0, 0, alpha]);
        assert_eq!(at(8, 4), [0, 255, 0, alpha]);
        assert_eq!(at(23, 15), [0, 255, 0, alpha]);
        assert_eq!(at(24, 15), [255, 0, 0, alpha]);
        assert_eq!(at(63, 47), [255, 0, 0, alpha]);
        let patch = read(
            &mut importer,
            &buffer.describe(),
            Region {
                x: 20,
                y: 10,
                width: 8,
                height: 8,
            },
        );
        assert_eq!(patch.len(), 8 * 8 * 4);
        assert_eq!(&patch[..4], [0, 255, 0, alpha]);
        assert_eq!(&patch[(7 * 8 + 7) * 4..][..4], [255, 0, 0, alpha]);

        if !producer.can_hold() {
            eprintln!("skipped the held write, which could hang this adapter");
            continue;
        }
        // A held write keeps the DMA-BUF unreadable until its gate opens.
        assert!(writers_done(buffer.fd()));
        let hold = producer
            .write_held(&buffer, full(64, 48), [0, 0, 255, alpha])
            .unwrap();
        assert!(
            !writers_done(buffer.fd()),
            "held write fence is not visible"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!writers_done(buffer.fd()));
        hold.release().unwrap();
        // The kernel's fence can follow Vulkan's idle queue by a moment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !writers_done(buffer.fd()) {
            assert!(
                std::time::Instant::now() < deadline,
                "released write never finished"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let pixels = read(&mut importer, &buffer.describe(), full(64, 48));
        assert!(
            pixels
                .as_chunks()
                .0
                .iter()
                .all(|p| *p == [0, 0, 255, alpha])
        );
    }
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn declared_parameters_must_fit_the_actual_dmabuf() {
    let importer = Importer::open(None).unwrap();
    let producer = Producer::open(importer.render_node()).unwrap();
    let candidates = modifiers(&importer, fourcc::ARGB8888);
    let buffer = producer
        .allocate(32, 16, fourcc::ARGB8888, &candidates)
        .unwrap();
    let base = buffer.describe();
    let kind = |result: io::Result<_>| result.map(|_| ()).unwrap_err().kind();
    let mut far = base;
    far.plane = ClientPlane {
        offset: u32::MAX,
        ..base.plane
    };
    assert_eq!(kind(importer.import(&far)), io::ErrorKind::InvalidInput);
    let mut tall = base;
    tall.height = 2048;
    tall.width = 2048;
    assert!(
        importer.import(&tall).is_err(),
        "oversized declaration accepted"
    );
    let mut zero = base;
    zero.width = 0;
    assert_eq!(kind(importer.import(&zero)), io::ErrorKind::InvalidInput);
    let mut unknown = base;
    unknown.format = ClientFormat {
        fourcc: fourcc::ARGB8888,
        modifier: 0x00ff_ffff_ffff_fffe,
    };
    assert_eq!(kind(importer.import(&unknown)), io::ErrorKind::Unsupported);
    let mut nv12 = base;
    nv12.format.fourcc = u32::from_le_bytes(*b"NV12");
    assert_eq!(kind(importer.import(&nv12)), io::ErrorKind::Unsupported);
    if candidates.contains(&0) {
        let linear = producer.allocate(32, 16, fourcc::ARGB8888, &[0]).unwrap();
        let mut narrow = linear.describe();
        narrow.plane.stride = 32 * 4 - 1;
        assert_eq!(kind(importer.import(&narrow)), io::ErrorKind::InvalidInput);
        assert!(importer.import(&linear.describe()).is_ok());
    }
    // A pipe is not a sized DMA-BUF.
    let (reader, _writer) = io::pipe().unwrap();
    let mut pipe = base;
    pipe.plane.fd = std::os::fd::AsFd::as_fd(&reader);
    assert!(importer.import(&pipe).is_err());
    assert!(importer.import(&base).is_ok());
}

#[test]
#[ignore = "requires two Vulkan adapters with DRM render nodes"]
fn a_buffer_from_another_adapter_is_refused_or_read_exactly() {
    let nodes: Vec<_> = (128..192)
        .map(|minor| libc::makedev(226, minor))
        .filter(|node| Producer::open(*node).is_ok())
        .collect();
    if nodes.len() < 2 {
        eprintln!("only one render node is available");
    }
    for node in &nodes {
        for other in nodes.iter().filter(|other| *other != node) {
            let mut importer = Importer::open(Some(*node)).unwrap();
            read_across_adapters(&mut importer, *other);
        }
    }
}

/// Offers `importer` a buffer from another render node, then one from its own.
fn read_across_adapters(importer: &mut Importer, other: u64) {
    let node = importer.render_node();
    let producer = Producer::open(other).unwrap();
    let candidates = modifiers(importer, fourcc::ARGB8888);
    let route = format!("226:{} on 226:{}", libc::minor(other), libc::minor(node));
    // The other driver may share no modifier with this one.
    match producer.allocate(16, 8, fourcc::ARGB8888, &candidates) {
        Ok(buffer) => {
            producer
                .write(&buffer, full(16, 8), [10, 20, 30, 255])
                .unwrap();
            match importer.import(&buffer.describe()) {
                Ok(image) => {
                    let mut out = Vec::new();
                    importer.read(&image, full(16, 8), &mut out).unwrap();
                    eprintln!("{route}: imported with modifier {:#x}", buffer.modifier);
                    assert!(out.as_chunks().0.iter().all(|p| *p == [10, 20, 30, 255]));
                }
                Err(error) => eprintln!("{route}: refused: {error}"),
            }
        }
        Err(error) => eprintln!("{route}: nothing to offer: {error}"),
    }
    // The importer stays usable for its own adapter.
    let local = Producer::open(node).unwrap();
    let buffer = local
        .allocate(16, 8, fourcc::ARGB8888, &candidates)
        .unwrap();
    local.write(&buffer, full(16, 8), [1, 2, 3, 255]).unwrap();
    let pixels = read(importer, &buffer.describe(), full(16, 8));
    assert_eq!(&pixels[..4], [1, 2, 3, 255]);
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn sequential_importers_keep_their_adapter_enumerable() {
    // Each display opens and drops its own importer. The NVIDIA 580 driver stopped
    // enumerating its devices after 16 instance teardowns in one process.
    let node = Importer::open(None).unwrap().render_node();
    for attempt in 0..40 {
        let importer = Importer::open(Some(node))
            .unwrap_or_else(|error| panic!("importer {attempt} failed: {error}"));
        assert_eq!(importer.render_node(), node);
        assert!(!importer.formats().is_empty());
    }
}
