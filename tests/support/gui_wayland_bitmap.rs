//! Scoped native PNG offers and normalized bytes through the platform service.

// Rust guideline compliant 2026-10-07
use super::*;

pub(super) const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 80, 244, 156, 251, 31, 0, 3,
    157, 2, 7, 215, 23, 198, 214, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
pub(super) fn png() -> vivid_sdk::gui::ClipboardPng {
    vivid_sdk::gui::ClipboardPng::from_encoded(vivid_sdk::gui::ImageFormat::Png, PNG).unwrap()
}
impl Fixture {
    pub(super) fn bitmap_key(
        &mut self,
        code: u32,
        serial: u32,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) -> bool {
        let status = match code {
            230 | 234 => {
                let offer = if code == 230 {
                    assert_eq!(self.clipboard.offer, self.clipboard.image_offer);
                    self.clipboard.offer.as_ref().unwrap()
                } else {
                    self.clipboard.stale.as_ref().unwrap()
                };
                let (mut reader, writer) = UnixStream::pair().unwrap();
                reader
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                offer.receive("image/png".into(), writer.as_fd());
                drop(writer);
                connection.flush().unwrap();
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).unwrap();
                if code == 230 {
                    assert_eq!(bytes, png().into_bytes());
                } else {
                    assert!(bytes.is_empty());
                }
                code as u8
            }
            231 | 232 | 235 | 236 => {
                let source = self
                    .clipboard
                    .manager
                    .as_ref()
                    .unwrap()
                    .create_data_source(qh, code);
                source.offer("image/png".into());
                self.clipboard
                    .device
                    .as_ref()
                    .unwrap()
                    .set_selection(Some(&source), serial);
                code as u8
            }
            233 => {
                assert!(self.clipboard.offer.is_some());
                assert_ne!(self.clipboard.image_offer, self.clipboard.offer);
                233
            }
            238 => {
                let fd = self.clipboard.held.pop().expect("stalled image source");
                assert!(File::from(fd).write_all(PNG).is_err());
                238
            }
            237 => {
                self.clipboard.stale = self.clipboard.offer.clone();
                237
            }
            _ => return false,
        };
        self.root_color = Some([status, 22, 77, 255]);
        self.draw(qh);
        true
    }
}
fn media(images: bool) -> (WaylandHost, platform::Host, Platform, Client, Frame) {
    let (platform, side) = if images {
        platform::Host::with_bitmap(true, false)
    } else {
        platform::Host::new(true)
    };
    platform.set_image_available(true);
    platform.set_active(true);
    let mut host = WaylandHost::with_clipboard(64, 48, side).unwrap();
    let client = client_with(&host, &[("VIVID_WAYLAND_CHECK_BITMAP", "1")]);
    let frame = next(&mut host);
    host.set_active(true);
    present(&mut host, &frame);
    (host, platform, Platform::new(), client, frame)
}
fn act(
    host: &mut WaylandHost,
    platform: &platform::Host,
    service: &mut Platform,
    frame: &Frame,
    code: u8,
) {
    key(host, frame.target, u32::from(code - 228));
    let result = wait(host, platform, service, [code, 22, 77, 255]);
    present(host, &result);
}
#[test]
fn png_exchange_requires_opt_in_and_preserves_independent_clipboard_owners() {
    let (mut host, platform, mut service, _client, a) = media(true);
    let (mut peer, other, mut peer_service, _other, b) = media(true);
    pump(&mut host, &platform, &mut service, 20);
    pump(&mut peer, &other, &mut peer_service, 20);
    act(&mut host, &platform, &mut service, &a, 230);
    act(&mut host, &platform, &mut service, &a, 231);
    let deadline = Instant::now() + Duration::from_secs(5);
    while service.image_writes != 1 {
        pump(&mut host, &platform, &mut service, 1);
        assert!(Instant::now() < deadline, "PNG writer did not complete");
    }
    for code in [232, 235, 236] {
        act(&mut host, &platform, &mut service, &a, code);
        pump(&mut host, &platform, &mut service, 30);
    }
    host.set_active(false);
    pump(&mut host, &platform, &mut service, 20);
    host.set_active(true);
    act(&mut host, &platform, &mut service, &a, 238);
    pump(&mut host, &platform, &mut service, 20);
    assert_eq!((service.image_reads, service.image_writes), (1, 1));
    act(&mut peer, &other, &mut peer_service, &b, 230);
    assert_eq!(peer_service.image_reads, 1);

    let (mut text, plain, mut service, _text, f) = media(false);
    plain.set_image_available(true);
    pump(&mut text, &plain, &mut service, 20);
    act(&mut text, &plain, &mut service, &f, 233);
    act(&mut text, &plain, &mut service, &f, 231);
    pump(&mut text, &plain, &mut service, 20);
    assert_eq!((service.image_reads, service.image_writes), (0, 0));
}
#[test]
fn withdrawn_png_offer_cannot_read_a_replacement() {
    let (mut host, platform, mut service, _client, frame) = media(true);
    pump(&mut host, &platform, &mut service, 20);
    act(&mut host, &platform, &mut service, &frame, 237);
    platform.set_image_available(false);
    pump(&mut host, &platform, &mut service, 20);
    act(&mut host, &platform, &mut service, &frame, 233);
    platform.set_image_available(true);
    pump(&mut host, &platform, &mut service, 20);
    act(&mut host, &platform, &mut service, &frame, 234);
    assert_eq!(service.image_reads, 0);
    act(&mut host, &platform, &mut service, &frame, 230);
    assert_eq!(service.image_reads, 1);
}
