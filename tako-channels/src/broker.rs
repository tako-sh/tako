//! Channel replay uses the same JetStream history for the development daemon
//! and deployed servers. Only a separate proxy process needs the owner socket.
//! Presence and ephemeral delivery do not open a stream or make replay calls.
mod history;
use crate::{
    ChannelAuthResponse, ChannelError, ChannelLifecycle, ChannelMessage, ChannelPublishPayload,
    ReplayCursor, store::Replay,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tako_broker::Bus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Result<T> = std::result::Result<T, ChannelError>;
type Heads = Vec<(String, i64)>;
const MAX_FRAME: usize = 8 << 20;
const TIMEOUT: Duration = Duration::from_secs(5);
fn unavailable(_: impl std::fmt::Display) -> ChannelError {
    ChannelError::Unavailable("channel replay unavailable; check tako broker status".into())
}
fn invalid(_: impl std::fmt::Display) -> ChannelError {
    ChannelError::Storage("invalid replay record".into())
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Publish(String, ChannelPublishPayload, Option<ChannelLifecycle>),
    Sync(String, ChannelLifecycle),
    Cursor(String, Option<ReplayCursor>),
    CloseMarker(String),
    Read(String, Option<ReplayCursor>, u32),
    Heads(Vec<String>, Option<u64>),
    Prune(usize),
}
#[derive(Serialize, Deserialize)]
struct Request {
    app: String,
    op: Operation,
}

pub(crate) enum Endpoint {
    Socket(PathBuf),
    Direct(Bus),
}

pub(crate) struct Client {
    app: String,
    endpoint: Endpoint,
    used: AtomicBool,
    prune_offset: Mutex<usize>,
    polled: Mutex<Option<(Vec<String>, u64)>>,
}
impl Client {
    pub(crate) fn new(endpoint: Endpoint, app: String) -> Self {
        Self {
            app,
            endpoint,
            used: AtomicBool::new(false),
            prune_offset: Mutex::default(),
            polled: Mutex::default(),
        }
    }
    fn call<T: DeserializeOwned>(&self, op: Operation) -> Result<T> {
        let request = Request {
            app: self.app.clone(),
            op,
        };
        // The first publish after restart can be rejected by a full stream.
        // It still needs the maintenance loop to reclaim expired records.
        self.used.store(true, Ordering::Relaxed);
        match &self.endpoint {
            Endpoint::Direct(bus) => {
                serde_json::from_value(history::execute(bus, request)?).map_err(invalid)
            }
            Endpoint::Socket(path) => Self::send(path, request),
        }
    }
    fn send<T: DeserializeOwned>(path: &std::path::Path, request: Request) -> Result<T> {
        let req = serde_json::to_vec(&request).map_err(invalid)?;
        if req.len() > MAX_FRAME {
            return Err(ChannelError::BadRequest("channel request too large".into()));
        }
        let mut socket = UnixStream::connect(path).map_err(unavailable)?;
        socket
            .set_write_timeout(Some(TIMEOUT))
            .map_err(unavailable)?;
        socket
            .set_read_timeout(Some(TIMEOUT))
            .map_err(unavailable)?;
        socket
            .write_all(&(req.len() as u32).to_be_bytes())
            .map_err(unavailable)?;
        socket.write_all(&req).map_err(unavailable)?;
        let mut size = [0; 4];
        socket.read_exact(&mut size).map_err(unavailable)?;
        let len = u32::from_be_bytes(size) as usize;
        if len > MAX_FRAME {
            return Err(invalid("length"));
        }
        let mut bytes = vec![0; len];
        socket.read_exact(&mut bytes).map_err(unavailable)?;
        serde_json::from_slice::<Result<T>>(&bytes).map_err(invalid)?
    }
}
impl Replay for Client {
    fn publish(
        &self,
        channel: &str,
        payload: &ChannelPublishPayload,
        lifecycle: Option<&ChannelLifecycle>,
    ) -> Result<(ChannelMessage, bool)> {
        self.call(Operation::Publish(
            channel.into(),
            payload.clone(),
            lifecycle.cloned(),
        ))
    }
    fn sync_channel(&self, channel: &str, auth: &ChannelAuthResponse) -> Result<()> {
        self.call(Operation::Sync(
            channel.into(),
            ChannelLifecycle {
                ephemeral: auth.ephemeral,
                replay_window_ms: auth.replay_window_ms,
                inactivity_ttl_ms: auth.inactivity_ttl_ms,
                keepalive_interval_ms: auth.keepalive_interval_ms,
                max_connection_lifetime_ms: auth.max_connection_lifetime_ms,
            },
        ))
    }
    fn replay_cursor(
        &self,
        channel: &str,
        requested: Option<ReplayCursor>,
    ) -> Result<Option<ReplayCursor>> {
        self.call(Operation::Cursor(channel.into(), requested))
    }
    fn close_marker(&self, channel: &str) -> Result<Option<ChannelMessage>> {
        self.call(Operation::CloseMarker(channel.into()))
    }
    fn read_after(
        &self,
        channel: &str,
        after: Option<ReplayCursor>,
        limit: u32,
    ) -> Result<Vec<ChannelMessage>> {
        // Subscribers treat a short logical page as the end of history. IPC
        // frames can be shorter, so follow continuations until that boundary.
        let mut after = after;
        let mut messages = Vec::new();
        while messages.len() < limit as usize {
            let remaining = limit - messages.len() as u32;
            let (page, more): (Vec<ChannelMessage>, bool) =
                self.call(Operation::Read(channel.into(), after, remaining))?;
            if !more {
                messages.extend(page);
                break;
            }
            after = Some(
                page.last()
                    .ok_or_else(|| invalid("empty page"))?
                    .id
                    .parse()?,
            );
            messages.extend(page);
        }
        Ok(messages)
    }
    fn latest_ids(&self, channels: &[String]) -> Result<(Heads, bool)> {
        let mut last = self.polled.lock();
        let since = last
            .as_ref()
            .filter(|(keys, _)| keys == channels)
            .map(|(_, seq)| *seq);
        let (heads, seq): (Heads, u64) = self.call(Operation::Heads(channels.to_vec(), since))?;
        *last = Some((channels.to_vec(), seq));
        Ok((heads, since.is_some_and(|previous| previous > seq)))
    }
    fn prune(&self) -> Result<()> {
        if self.used.load(Ordering::Relaxed) {
            let mut offset = self.prune_offset.lock();
            *offset = self.call(Operation::Prune(*offset))?;
        }
        Ok(())
    }
}

fn reply<T: Serialize>(answer: Result<T>) -> Vec<u8> {
    serde_json::to_vec(&answer).expect("serializable replay reply")
}

/// The listener belongs to the primary server. Hold a permit until blocking
/// broker work actually finishes, even if the caller disconnects.
pub async fn serve(
    listener: tokio::net::UnixListener,
    bus: Bus,
    request_broker: impl Fn() + Send + Sync + 'static,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let address = listener.local_addr()?;
    let path = address
        .as_pathname()
        .ok_or_else(|| std::io::Error::other("unnamed replay listener"))?;
    let owner = std::fs::symlink_metadata(path)?.uid();
    let slots = Arc::new(tokio::sync::Semaphore::new(32));
    let request_broker = Arc::new(request_broker);
    loop {
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .expect("replay semaphore");
        let (mut socket, _) = listener.accept().await?;
        if !socket.peer_cred().is_ok_and(|cred| cred.uid() == owner) {
            continue;
        }
        let bus = bus.clone();
        let request_broker = request_broker.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(TIMEOUT, async move {
                let len = socket.read_u32().await? as usize;
                if len > MAX_FRAME {
                    return Ok(());
                }
                let mut bytes = vec![0; len];
                socket.read_exact(&mut bytes).await?;
                let req: Request = serde_json::from_slice(&bytes)?;
                if !bus.online() {
                    request_broker();
                    // Wait only before dispatch. Never repeat a write when
                    // the original acknowledgement might have been lost.
                    for _ in 0..60 {
                        if bus.online() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                let response = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    history::dispatch(&bus, req)
                })
                .await?;
                if response.len() > MAX_FRAME {
                    return Ok(());
                }
                socket.write_u32(response.len() as u32).await?;
                socket.write_all(&response).await?;
                Ok::<(), std::io::Error>(())
            })
            .await;
        });
    }
}
