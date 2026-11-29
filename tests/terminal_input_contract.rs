//! Terminal-input codecs are available while generic hosts decline live grants.
#![cfg(feature = "presenter")]

// Rust guideline compliant 2026-10-07

use std::io;

use vivid_protocol::{
    messages::ERROR_UNSUPPORTED_PROFILE,
    registry::TERMINAL_INPUT,
    revision::{GrantGeneration, InputEpoch, TargetGeneration},
};
use vivid_sdk::{
    PresenterError, ProducerAuthentication, ProducerConfig, Session,
    presenter::{MediaConfig, PresenterConfig, SocketListener, VirtualVivid},
    terminal_input::{Binding, Grant, Operation, Record},
};

#[test]
fn generic_presenter_declines_terminal_input_without_a_pty_owner() -> io::Result<()> {
    let listener = SocketListener::bind("tcp:127.0.0.1:0")?;
    let mut config = PresenterConfig::terminal(MediaConfig::default());
    config.supported_profiles.push(TERMINAL_INPUT.into());
    let refused = VirtualVivid::start_configured(listener, config, None).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::Unsupported);

    let listener = SocketListener::bind("tcp:127.0.0.1:0")?;
    let presenter = VirtualVivid::start(listener, MediaConfig::default())?;
    presenter.update_metrics(1, 80, 24, (8, 16));
    let producer = || -> io::Result<ProducerConfig> {
        Ok(ProducerConfig {
            endpoint_control: Some(presenter.endpoint()),
            authentication: ProducerAuthentication::root_hex(&presenter.issue_pane_capability(1)?)?,
            ..ProducerConfig::default()
        })
    };
    let mut config = producer()?;
    config.optional_profiles.push(TERMINAL_INPUT.into());
    config.optional_profiles.sort();
    let session = Session::connect(config)?;
    assert!(!session.supports(TERMINAL_INPUT));

    let mut config = producer()?;
    config.required_profiles.push(TERMINAL_INPUT.into());
    config.required_profiles.sort();
    let err = Session::connect(config).unwrap_err();
    let rejection = err
        .get_ref()
        .and_then(|error| error.downcast_ref::<PresenterError>())
        .unwrap();
    assert_eq!(rejection.code, ERROR_UNSUPPORTED_PROFILE);
    Ok(())
}

#[test]
fn sdk_reexports_the_registered_terminal_input_codec() {
    let binding = Record {
        grant: Grant {
            binding: Binding {
                context_id: 1,
                target_generation: TargetGeneration::new(2),
                epoch: InputEpoch::new(3),
            },
            generation: GrantGeneration::ZERO,
        },
        operation: Operation::Bind,
    };
    assert_eq!(binding.record_type(), 0x703a);
    assert_eq!(
        binding.encode().unwrap(),
        b"\xa2\x00\x00\x03\xa4\x00\x01\x01\x02\x02\x03\x03\x00",
    );
}
