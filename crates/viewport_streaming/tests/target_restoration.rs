use viewport_streaming::RenderServerInterface;
use viewport_protocol::{ViewportCommand, ViewportCommandEnvelope, RendererConfiguration};

#[test]
fn uncommitted_target_blocks_mutations_and_releases_only_after_owner_commit() {
    let bus = RenderServerInterface::default();
    bus.begin_target_restoration("trusted-local-launch".into(), None).unwrap();
    let write = || ViewportCommandEnvelope::new("ordinary-write", ViewportCommand::SetRendererConfiguration {
        configuration: RendererConfiguration::default(),
    });
    assert!(bus.submit_viewport_command(write()).is_err());
    assert!(bus.submit_viewport_command(ViewportCommandEnvelope::new("read", ViewportCommand::RequestSnapshot)).is_ok());
    bus.commit_target_restoration().unwrap();
    assert!(bus.submit_viewport_command(write()).is_ok());
}
