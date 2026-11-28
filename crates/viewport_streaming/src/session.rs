//! WebRTC signaling-to-streaming session coordination.
//!
//! Signaling connections carry only SDP, ICE, and lifecycle messages. Once a
//! connection is accepted, this manager creates one isolated StreamingSession.

use anyhow::Result;
use log::{error, info, warn};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, mpsc::Receiver},
    time::Duration,
};
use tokio::sync::mpsc;
use viewport_protocol::{CodecId, SessionId, SessionRole};

use crate::RenderServerInterface;
use crate::VideoFrame;
use crate::config::StreamingConfig;
use crate::frame_metrics::FrameTransportMetrics;
use crate::signaling::{SessionCommand, SignalingMessage};
use crate::stream_session::{FramePump, StreamingSession};

/// Coordinates signaling lifecycle with per-client GStreamer sessions.
pub struct WebRtcSessionManager {
    config: StreamingConfig,
    frame_pump: FramePump,
    interface: RenderServerInterface,
}

/// Shared application-session admission: one controller and any number of
/// observers. The renderer and frame source remain shared elsewhere.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionAdmission {
    state: Arc<Mutex<SessionAdmissionState>>,
}

#[derive(Debug, Default)]
struct SessionAdmissionState {
    roles: HashMap<SessionId, SessionRole>,
    controller: Option<SessionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionAdmissionError {
    ControllerAlreadyAssigned,
    SessionAlreadyRegistered,
}

impl SessionAdmission {
    pub(crate) fn register(
        &self,
        session_id: SessionId,
        role: SessionRole,
    ) -> Result<(), SessionAdmissionError> {
        let mut state = self
            .state
            .lock()
            .expect("session admission state is not poisoned");
        if state.roles.contains_key(&session_id) {
            return Err(SessionAdmissionError::SessionAlreadyRegistered);
        }
        if role == SessionRole::Controller && state.controller.is_some() {
            return Err(SessionAdmissionError::ControllerAlreadyAssigned);
        }
        if role == SessionRole::Controller {
            state.controller = Some(session_id.clone());
        }
        state.roles.insert(session_id, role);
        Ok(())
    }

    pub(crate) fn unregister(&self, session_id: &SessionId) -> bool {
        let mut state = self
            .state
            .lock()
            .expect("session admission state is not poisoned");
        let removed = state.roles.remove(session_id).is_some();
        if state.controller.as_ref() == Some(session_id) {
            state.controller = None;
        }
        removed
    }
}

impl WebRtcSessionManager {
    pub fn new(
        config: StreamingConfig,
        frame_receiver: Receiver<VideoFrame>,
        interface: RenderServerInterface,
        frame_metrics: FrameTransportMetrics,
    ) -> Self {
        if let Err(error) = interface.publish_authorization_policy(config.authorization.clone()) {
            error!("[viewport-session] invalid authorization policy: {error:?}");
        }
        Self {
            config,
            frame_pump: FramePump::new(frame_receiver, frame_metrics),
            interface,
        }
    }

    pub async fn run(self, mut session_rx: mpsc::Receiver<SessionCommand>) -> Result<()> {
        let runtime_handle = tokio::runtime::Handle::current();
        let frame_router = self.frame_pump.router();
        let admission = SessionAdmission::default();
        let mut sessions: HashMap<u64, StreamingSession> = HashMap::new();
        let mut event_tick = tokio::time::interval(Duration::from_millis(16));

        info!("[viewport-session] session manager started");

        loop {
            let next_command = tokio::select! {
                command = session_rx.recv() => command,
                _ = event_tick.tick() => {
                    for _ in 0..self.interface.pending_event_count() {
                        let Some(event) = self.interface.pop_viewport_event() else {
                            break;
                        };
                        for session in sessions.values() {
                            session.queue_authoritative_event(event.clone());
                        }
                    }
                    for session in sessions.values() {
                        session.flush_authoritative_events();
                    }
                    continue;
                }
            };

            let Some(command) = next_command else {
                break;
            };

            match command {
                SessionCommand::ClientConnected {
                    connection_id,
                    reply_tx,
                    initial_viewport,
                    supported_codecs,
                } => {
                    if sessions.contains_key(&connection_id) {
                        send_error(
                            &reply_tx,
                            "connection_already_registered",
                            "signaling connection already has a streaming session",
                        )
                        .await;
                        warn!(
                            "[viewport-session] rejected duplicate connection {}",
                            connection_id
                        );
                        continue;
                    }

                    let session = match StreamingSession::new(
                        &self.config,
                        connection_id,
                        reply_tx.clone(),
                        frame_router.clone(),
                        runtime_handle.clone(),
                        self.interface.clone(),
                        initial_viewport,
                        supported_codecs,
                        admission.clone(),
                    ) {
                        Ok(session) => session,
                        Err(error) => {
                            send_error(&reply_tx, "session_creation_failed", &error.to_string())
                                .await;
                            error!(
                                "[viewport-session] failed to create connection {}: {error:?}",
                                connection_id
                            );
                            continue;
                        }
                    };

                    let offer = match session.create_offer().await {
                        Ok(offer) => offer,
                        Err(error) => {
                            send_error(&reply_tx, "offer_creation_failed", &error.to_string())
                                .await;
                            error!(
                                "[viewport-session] failed to create offer for connection {}: {error:?}",
                                connection_id
                            );
                            continue;
                        }
                    };

                    if reply_tx
                        .send(SignalingMessage::Offer { sdp: offer })
                        .await
                        .is_err()
                    {
                        warn!(
                            "[viewport-session] signaling peer closed before offer for connection {}",
                            connection_id
                        );
                        continue;
                    }

                    sessions.insert(connection_id, session);
                }
                SessionCommand::ReceivedAnswer { connection_id, sdp } => {
                    let Some(session) = sessions.get(&connection_id) else {
                        warn!(
                            "[viewport-session] ignored SDP answer from unknown connection {}",
                            connection_id
                        );
                        continue;
                    };

                    if let Err(error) = session.apply_answer(sdp).await {
                        error!(
                            "[viewport-session] failed to apply SDP answer for connection {}: {error:?}",
                            connection_id
                        );
                    }
                }
                SessionCommand::ReceivedIceCandidate {
                    connection_id,
                    candidate,
                    sdp_mid,
                    sdp_mline_index,
                } => {
                    let Some(session) = sessions.get(&connection_id) else {
                        warn!(
                            "[viewport-session] ignored ICE candidate from unknown connection {}",
                            connection_id
                        );
                        continue;
                    };

                    session.apply_ice(candidate, sdp_mid, sdp_mline_index);
                }
                SessionCommand::ClientDisconnected { connection_id } => {
                    if sessions.remove(&connection_id).is_some() {
                        info!(
                            "[viewport-session] disconnected streaming session {}",
                            connection_id
                        );
                    } else {
                        warn!(
                            "[viewport-session] ignored stale disconnect from connection {}",
                            connection_id
                        );
                    }
                }
            }
        }

        drop(sessions);
        info!("[viewport-session] session manager stopped");
        Ok(())
    }
}

async fn send_error(reply_tx: &mpsc::Sender<SignalingMessage>, code: &str, message: &str) {
    let _ = reply_tx
        .send(SignalingMessage::Error {
            code: code.to_owned(),
            message: message.to_owned(),
        })
        .await;
}

#[cfg(test)]
#[path = "../tests/unit/session.rs"]
mod tests;
