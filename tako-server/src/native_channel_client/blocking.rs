use super::{BrokerLink, app_scope};
use crate::channels::ChannelTargetResolver;
use crate::native_channels::Client;
use std::{
    io,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use tako_channels::{ChannelLifecycle, ChannelMessage, ChannelPublishPayload, TrustedPublication};
use tako_core::{ErrorCode, SocketError};
use tako_network::ProjectEnv;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_PAYLOAD: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(20);
struct Publication {
    app: ProjectEnv,
    channel: String,
    payload: ChannelPublishPayload,
    lifecycle: Option<ChannelLifecycle>,
    deadline: Instant,
    reply: mpsc::SyncSender<Result<ChannelMessage, SocketError>>,
    _bytes: OwnedSemaphorePermit,
}

/// A bounded synchronous bridge for WorkflowManager's synchronous publisher closure.
/// The receiver thread owns no sender, so dropping the publisher terminates it.
#[derive(Clone)]
pub(crate) struct BlockingPublisher {
    sender: mpsc::SyncSender<Publication>,
    budget: Arc<Semaphore>,
}
impl BlockingPublisher {
    pub(crate) fn new(client: Client, resolve: ChannelTargetResolver) -> io::Result<Self> {
        Self::with_link(Arc::new(client), resolve)
    }
    fn with_link(link: Arc<dyn BrokerLink>, resolve: ChannelTargetResolver) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (sender, receiver) = mpsc::sync_channel::<Publication>(64);
        std::thread::Builder::new()
            .name("native-channel-publisher".into())
            .spawn(move || {
                while let Ok(publication) = receiver.recv() {
                    if publication.deadline <= Instant::now() {
                        let _ = publication.reply.send(Err(busy(
                            "native channel publication expired before dispatch",
                        )));
                        continue;
                    }
                    let remaining = publication
                        .deadline
                        .saturating_duration_since(Instant::now());
                    let result = runtime
                        .block_on(async {
                            tokio::time::timeout(remaining, send(&*link, &resolve, &publication))
                                .await
                        })
                        .unwrap_or_else(|_| {
                            Err(busy("native channel publication acknowledgement timed out"))
                        });
                    let _ = publication.reply.send(result);
                }
            })?;
        Ok(Self {
            sender,
            budget: Arc::new(Semaphore::new(8 * MAX_PAYLOAD)),
        })
    }
    /// Publish a trusted publication. The acknowledgement names the public
    /// channel, never the stream key the broker stores it under.
    pub(crate) fn publish(
        &self,
        app: &str,
        publication: &TrustedPublication,
    ) -> Result<serde_json::Value, SocketError> {
        let deadline = Instant::now() + DEADLINE;
        let app = app_scope(app).map_err(|_| "invalid channel app scope")?;
        let channel = publication.stream.key().to_owned();
        if channel.len() > 1024 {
            return Err(too_large());
        }
        let encoded = serde_json::to_vec(&publication.payload)
            .map_err(|_| SocketError::new(ErrorCode::InvalidRequest, "invalid channel payload"))?;
        if encoded.len() > MAX_PAYLOAD {
            return Err(too_large());
        }
        let bytes = self
            .budget
            .clone()
            .try_acquire_many_owned((encoded.len() + 20 * 1024) as u32)
            .map_err(|_| busy("native channel publisher is busy"))?;
        let (reply, receive) = mpsc::sync_channel(1);
        self.sender
            .try_send(Publication {
                app,
                channel,
                payload: publication.payload.clone(),
                lifecycle: publication.lifecycle.clone(),
                deadline,
                reply,
                _bytes: bytes,
            })
            .map_err(|_| busy("native channel publisher is unavailable or busy"))?;
        let message = receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| busy("native channel publication acknowledgement timed out"))??;
        serde_json::to_value(publication.stream.public(message))
            .map_err(|_| "invalid native channel acknowledgement".into())
    }
}
/// The publisher or broker cannot take the publication now; it may later.
fn busy(message: &str) -> SocketError {
    SocketError::new(ErrorCode::Unavailable, message)
}

fn too_large() -> SocketError {
    SocketError::new(
        ErrorCode::InvalidRequest,
        "native channel publication exceeds limits",
    )
}

async fn send(
    link: &dyn BrokerLink,
    resolve: &ChannelTargetResolver,
    publication: &Publication,
) -> Result<ChannelMessage, SocketError> {
    // Resolve at dispatch, so a publish queued before a rollout doesn't
    // register obsolete credentials after it.
    let target = resolve(publication.app.as_str()).map_err(|error| match error {
        // The app has no channels until a release that uses them deploys.
        tako_channels::ChannelError::NotProvisioned => error.into(),
        _ => busy("channel credentials unavailable"),
    })?;
    link.register(publication.app.clone(), target)
        .await
        .map_err(|_| busy("native channel registration rejected or unavailable"))?;
    // The lifecycle travels with the publish: the broker applies it only once
    // the stream accepts the message.
    link.publish(
        publication.app.clone(),
        publication.channel.clone(),
        publication.payload.clone(),
        publication
            .lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.ephemeral),
        publication.lifecycle.clone(),
    )
    .await
    .map_err(
        |error| match crate::native_channels::publish_refusal(&error) {
            Some(refusal) => refusal.into(),
            None => "native channel publication rejected or acknowledgement lost".into(),
        },
    )
}

#[cfg(test)]
mod tests;
