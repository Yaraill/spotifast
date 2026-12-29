//! Only commands documented by Spotify's Soloist WebSocket API. Context
//! loads retain their offsets through Spotifast's existing Spotify API path.
use crate::{
    api::{client::ApiError, models::*},
    backend::{ApiRequest, ApiResponse, RemoteAction},
};
use anyhow::{Context, Result, bail};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
pub async fn connect(port: u16) -> Result<Socket> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(4 * 1024 * 1024))
        .max_frame_size(Some(4 * 1024 * 1024));
    let (socket, _) = tokio_tungstenite::connect_async_with_config(
        format!("ws://127.0.0.1:{port}"),
        Some(config),
        false,
    )
    .await?;
    Ok(socket)
}
pub async fn send(socket: &mut Socket, mut body: Value) -> Result<()> {
    body["type"] = json!("command");
    socket.send(Message::Text(body.to_string().into())).await?;
    Ok(())
}
pub async fn send_reconnecting(socket: &mut Socket, port: u16, body: Value) -> Result<bool> {
    if send(socket, body.clone()).await.is_ok() {
        return Ok(false);
    }
    *socket = tokio::time::timeout(Duration::from_secs(5), connect(port))
        .await
        .context("Soloist's local API did not reconnect in time")??;
    send(socket, body).await?;
    Ok(true)
}
pub async fn receive(socket: &mut Socket) -> Result<Value> {
    loop {
        match socket.next().await.context("Soloist disconnected")?? {
            Message::Text(text) => return Ok(serde_json::from_str(&text)?),
            Message::Close(_) => bail!("Soloist disconnected"),
            Message::Ping(_) => socket.flush().await?,
            _ => {}
        }
    }
}

pub async fn receive_reconnecting(socket: &mut Socket, port: u16) -> Result<(Option<Value>, bool)> {
    match receive(socket).await {
        Ok(message) => Ok((Some(message), false)),
        Err(_) => {
            *socket = tokio::time::timeout(Duration::from_secs(5), connect(port))
                .await
                .context("Soloist's local API did not reconnect in time")??;
            Ok((None, true))
        }
    }
}

/// Reads out everything an idle socket has received, without waiting for
/// more, and reports whether the socket is still open. A ping read here is
/// answered when the next command is written.
async fn drain(socket: &mut Socket) -> bool {
    // The runtime notices arrivals between polls; give it that chance first.
    tokio::task::yield_now().await;
    loop {
        // Unconstrained: a used-up task budget would look like an empty socket.
        match tokio::task::unconstrained(socket.next()).now_or_never() {
            None => return true,
            Some(Some(Ok(Message::Close(_)) | Err(_)) | None) => return false,
            Some(Some(Ok(_))) => {}
        }
    }
}

#[derive(Default)]
struct Endpoint {
    port: Option<u16>,
    device: Option<Device>,
    active: bool,
}
#[derive(Clone, Default)]
pub struct Client {
    endpoint: Arc<RwLock<Endpoint>>,
    /// Soloist acknowledgements have command names, not request IDs.
    /// Keep one persistent command WebSocket per active Soloist port.
    /// Soloist also broadcasts its state and queue on it, in the same shape
    /// as the answers, and nobody reads it between commands: `rpc_unlocked`
    /// reads those out before each command, or the oldest of them would be
    /// taken for the answer.
    conn: Arc<tokio::sync::Mutex<Option<(u16, Socket)>>>,
    /// How far behind Soloist's position the sound is, in our audio route.
    audio_delay_ms: Arc<AtomicU32>,
    /// The Autoplay setting turned off; on by default, as the setting is.
    no_autoplay: Arc<AtomicBool>,
}
impl Client {
    pub fn bind(&self, device: Option<Device>) {
        self.endpoint
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .device = device;
    }
    pub fn listening(&self, port: Option<u16>) {
        let mut state = self.endpoint.write().unwrap_or_else(|e| e.into_inner());
        state.port = port;
        state.active = false;
    }
    pub fn active(&self, active: bool) {
        self.endpoint
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .active = active;
    }
    /// Lyrics and the clock follow what is heard, not what Soloist has sent.
    pub fn audio_delay(&self, ms: u32) {
        self.audio_delay_ms.store(ms, Ordering::Relaxed);
    }
    /// Follows the Autoplay setting: see `single_song`.
    pub fn set_autoplay(&self, on: bool) {
        self.no_autoplay.store(!on, Ordering::Relaxed);
    }
    fn autoplay(&self) -> bool {
        !self.no_autoplay.load(Ordering::Relaxed)
    }
    pub fn clear(&self) {
        *self.endpoint.write().unwrap_or_else(|e| e.into_inner()) = Endpoint::default();
    }

    pub async fn dispatch(&self, request: &ApiRequest) -> Option<ApiResponse> {
        let (port, device, active) = {
            let state = self.endpoint.read().unwrap_or_else(|e| e.into_inner());
            (state.port?, state.device.clone()?, state.active)
        };
        match request {
            ApiRequest::PlaybackState { seq } if active => {
                let state = self
                    .rpc(port, json!({"command":"get_state"}), Some("playback_state"))
                    .await;
                if state
                    .as_ref()
                    .is_ok_and(|state| state["is_active"] == false)
                {
                    self.active(false);
                    return None;
                }
                let result = state
                    .and_then(|state| {
                        playback(&state, device, self.audio_delay_ms.load(Ordering::Relaxed))
                    })
                    .map(Some)
                    .map_err(failure);
                Some(ApiResponse::PlaybackState { seq: *seq, result })
            }
            ApiRequest::Queue { seq } if active => {
                let state = self
                    .rpc(port, json!({"command":"get_state"}), Some("playback_state"))
                    .await;
                if state
                    .as_ref()
                    .is_ok_and(|state| state["is_active"] == false)
                {
                    self.active(false);
                    return None;
                }
                let result = async {
                    let state = state?;
                    let queue = self
                        .rpc(
                            port,
                            json!({"command":"get_queue", "limit":0}),
                            Some("queue_changed"),
                        )
                        .await?;
                    Ok(Queue {
                        currently_playing: item(&state["item"]),
                        queue: queue["upcoming"]
                            .as_array()
                            .context("Missing Soloist queue")?
                            .iter()
                            .filter_map(|entry| item(&entry["item"]))
                            .collect(),
                    })
                }
                .await
                .map_err(failure);
                Some(ApiResponse::Queue { seq: *seq, result })
            }
            ApiRequest::Remote {
                action, device_id, ..
            } if device_id.is_some() && device_id == &device.id => {
                let commands = commands(request, self.autoplay())?;
                let result = async {
                    let mut conn = self.conn.lock().await;
                    for command in commands {
                        self.rpc_unlocked(&mut conn, port, command, None).await?;
                    }
                    Ok(())
                }
                .await
                .map_err(failure);
                Some(ApiResponse::Remote {
                    action: *action,
                    result,
                })
            }
            ApiRequest::ShufflePlay {
                device_id,
                play,
                shuffle,
            } if device_id.is_some() && device_id == &device.id => {
                let play_cmd = play_command(play, self.autoplay())?;
                let result = async {
                    let mut conn = self.conn.lock().await;
                    let shuffle_cmd = json!({"command":"set_shuffle", "enabled":shuffle});
                    match self
                        .rpc_unlocked(&mut conn, port, shuffle_cmd.clone(), None)
                        .await
                    {
                        Ok(_) => {
                            self.rpc_unlocked(&mut conn, port, play_cmd, None).await?;
                        }
                        Err(_) => {
                            self.rpc_unlocked(&mut conn, port, play_cmd, None).await?;
                            if (!*shuffle || play.context_uri.is_some())
                                && let Err(error) =
                                    self.rpc_unlocked(&mut conn, port, shuffle_cmd, None).await
                            {
                                log::warn!("Soloist shuffle after starting failed: {error}");
                            }
                        }
                    }
                    Ok(())
                }
                .await
                .map_err(failure);
                // The same answer the Web API's shuffle play gives.
                Some(ApiResponse::Remote {
                    action: RemoteAction::Play,
                    result,
                })
            }
        // Adding remains on the existing serialized queue writer, so an
        // album and a single addition cannot overtake one another.
        _ => None,
        }
    }

    /// Spotify's cloud playback cache can keep reporting our own Soloist as
    /// playing (or briefly report 204 None) for several seconds after an
    /// output-switch restart, while the fresh local child is still paused or
    /// inactive. Replace that stale or missing cloud snapshot with the local
    /// child's real state so restoration never skips seeking and resuming.
    pub async fn reconcile_inactive_playback(&self, state: &mut Option<PlaybackState>) {
        let (port, device, active) = {
            let endpoint = self.endpoint.read().unwrap_or_else(|e| e.into_inner());
            match (endpoint.port, endpoint.device.clone(), endpoint.active) {
                (Some(port), Some(device), active) => (port, device, active),
                _ => return,
            }
        };
        if active {
            return;
        }
        let own_cloud = state.as_ref().is_some_and(|cloud| {
            cloud.device.as_ref().and_then(|d| d.id.as_deref()) == device.id.as_deref()
        });
        let empty_cloud = state.is_none();
        if !own_cloud && !empty_cloud {
            return;
        }
        match self
            .rpc(port, json!({"command":"get_state"}), Some("playback_state"))
            .await
        {
            Ok(local) => {
                let local_active = local["is_active"] == true;
                self.active(local_active);
                let delay_ms = self.audio_delay_ms.load(Ordering::Relaxed);
                if let Ok(parsed) = playback(&local, device, delay_ms) {
                    if own_cloud || parsed.is_playing || parsed.item.is_some() {
                        *state = Some(parsed);
                    }
                } else if let Some(cloud) = state.as_mut() {
                    cloud.is_playing = false;
                    if let Some(d) = cloud.device.as_mut() {
                        d.is_active = false;
                    }
                }
            }
            Err(_) => {
                if let Some(cloud) = state.as_mut() {
                    cloud.is_playing = false;
                    if let Some(d) = cloud.device.as_mut() {
                        d.is_active = false;
                    }
                }
            }
        }
    }
    async fn rpc(&self, port: u16, body: Value, response_type: Option<&str>) -> Result<Value> {
        let mut conn = self.conn.lock().await;
        self.rpc_unlocked(&mut conn, port, body, response_type).await
    }
    async fn rpc_unlocked(
        &self,
        conn: &mut Option<(u16, Socket)>,
        port: u16,
        body: Value,
        response_type: Option<&str>,
    ) -> Result<Value> {
        if self.endpoint.read().unwrap_or_else(|e| e.into_inner()).port != Some(port) {
            *conn = None;
            bail!("Soloist restarted before this command could be sent");
        }
        if conn.as_ref().is_some_and(|(bound, _)| *bound != port) {
            *conn = None;
        }
        if let Some((_, socket)) = conn.as_mut()
            && !drain(socket).await
        {
            log::debug!("Soloist command socket closed; reconnecting");
            *conn = None;
        }
        for attempt in 0..2 {
            let reused = conn.is_some();
            let mut sent = false;
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                let (_, socket) = match conn.as_mut() {
                    Some(existing) => existing,
                    None => {
                        let created = connect(port).await?;
                        conn.insert((port, created))
                    }
                };
                send(socket, body.clone()).await?;
                sent = true;
                loop {
                    let response = receive(socket).await?;
                    let kind = response["type"].as_str().unwrap_or_default();
                    if kind == "error" {
                        return Ok(response);
                    }
                    if response_type == Some(kind)
                        || (response_type.is_none()
                            && kind == "command_result"
                            && response["command"] == body["command"])
                    {
                        return Ok(response);
                    }
                }
            })
            .await;
            match result {
                Ok(Ok(response)) => {
                    if response["type"] == "error" {
                        bail!("Soloist refused this command. Check its connection and try again.");
                    }
                    return Ok(response);
                }
                Ok(Err(error)) => {
                    // After a completed send on a reused socket, Soloist may
                    // have acted even if the reply was lost.
                    let retry =
                        reused && attempt == 0 && (!sent || is_idempotent_command(&body));
                    *conn = None;
                    if !retry {
                        return Err(error);
                    }
                    log::debug!("Soloist command socket dropped ({error}); reconnecting");
                }
                Err(_) => {
                    *conn = None;
                    bail!("Soloist did not answer in time");
                }
            }
        }
        unreachable!("loop returns within two attempts")
    }
}
fn is_idempotent_command(body: &Value) -> bool {
    match body["command"].as_str() {
        // Resuming is idempotent. Loading a URI starts playback from its beginning.
        Some("play") => body.get("uri").is_none(),
        Some(
            "get_state" | "get_queue" | "pause" | "seek" | "set_volume" | "set_shuffle"
            | "set_repeat_track" | "set_repeat_context",
        ) => true,
        _ => false,
    }
}

/// The song to hand Soloist's `play`, when the request is one song with
/// nothing around it, from its start: a one-song list (a search row) or a
/// track as its own context (`play-uri`, `play-search`).
///
/// The Web API plays either as a list with no context, so the song stops at
/// its end; Soloist's own `play` with the song's URI loads it as a context of
/// its own, and Spotify's Autoplay carries on from it, as a song from a search
/// does in the Spotify apps and in local playback (see `local_load`). Soloist
/// has no Autoplay switch of its own, so with Autoplay off the song keeps the
/// Web API route and stops where it ends.
fn single_song(play: &crate::api::PlayRequest, autoplay: bool) -> Option<&str> {
    let uri = match (play.uris.as_slice(), play.context_uri.as_deref()) {
        ([uri], None) => uri.as_str(),
        ([], Some(context)) => context,
        _ => return None,
    };
    let id = uri.strip_prefix("spotify:track:")?;
    (autoplay
        && !id.is_empty()
        && !id.contains(':')
        && play.position_ms == 0
        && play
            .offset_uri
            .as_deref()
            .is_none_or(|offset| offset == uri)
        && play.offset_position.is_none_or(|position| position == 0))
    .then_some(uri)
}

/// Shuffle Play of one song: shuffle on first, so what Autoplay adds after
/// it plays shuffled too, as the Web API's shuffle play would.
#[cfg(test)]
fn shuffle_play_commands(play: &crate::api::PlayRequest, autoplay: bool) -> Option<Vec<Value>> {
    Some(vec![
        json!({"command":"set_shuffle", "enabled":true}),
        json!({"command":"play", "uri":single_song(play, autoplay)?}),
    ])
}

fn failure(error: anyhow::Error) -> ApiError {
    ApiError::Network(error.to_string())
}

fn play_command(play: &crate::api::PlayRequest, autoplay: bool) -> Option<Value> {
    if let Some(uri) = single_song(play, autoplay) {
        return Some(json!({"command":"play", "uri":uri}));
    }
    if play.offset_uri.is_some() || play.offset_position.is_some() || play.position_ms != 0 {
        return None;
    }
    if let Some(context_uri) = &play.context_uri
        && play.uris.is_empty()
        && !context_uri.starts_with("spotify:track:")
        && !context_uri.starts_with("spotify:episode:")
    {
        Some(json!({"command":"play", "uri":context_uri}))
    } else {
        // Preserve context, ordering and selected occurrence.
        None
    }
}

fn commands(request: &ApiRequest, autoplay: bool) -> Option<Vec<Value>> {
    let ApiRequest::Remote {
        action,
        play,
        position_ms,
        percent,
        flag,
        repeat,
        ..
    } = request
    else {
        return None;
    };
    let command = match action {
        // An output switch kept the item but reset its clock. These two
        // commands share the command socket and complete in order.
        RemoteAction::Play if play.is_none() && *position_ms > 0 => {
            return Some(vec![
                json!({"command":"seek", "position_ms":position_ms}),
                json!({"command":"play"}),
            ]);
        }
        RemoteAction::Play if play.is_none() => json!({"command":"play"}),
        RemoteAction::Play => play_command(play.as_ref()?, autoplay)?,
        RemoteAction::Pause if *position_ms > 0 => {
            return Some(vec![
                json!({"command":"pause"}),
                json!({"command":"seek", "position_ms":position_ms}),
            ]);
        }
        RemoteAction::Pause => json!({"command":"pause"}),
        RemoteAction::Next => json!({"command":"skip_next"}),
        RemoteAction::Previous => json!({"command":"skip_prev"}),
        RemoteAction::Seek => json!({"command":"seek", "position_ms":position_ms}),
        RemoteAction::Volume { .. } => json!({"command":"set_volume", "volume":percent.min(&100)}),
        RemoteAction::Shuffle => json!({"command":"set_shuffle", "enabled":flag}),
        RemoteAction::Repeat if repeat == "track" => {
            return Some(vec![
                json!({"command":"set_repeat_context", "enabled":false}),
                json!({"command":"set_repeat_track", "enabled":true}),
            ]);
        }
        RemoteAction::Repeat => {
            return Some(vec![
                json!({"command":"set_repeat_track", "enabled":repeat == "track"}),
                json!({"command":"set_repeat_context", "enabled":repeat == "context"}),
            ]);
        }
    };
    Some(vec![command])
}
fn name(entity: &Value) -> String {
    entity["decorations"]["identity"]["name"]
        .as_str()
        .unwrap_or_default()
        .into()
}
fn uri(entity: &Value) -> String {
    entity["uri"].as_str().unwrap_or_default().into()
}
fn id(entity: &Value) -> Option<String> {
    uri(entity)
        .rsplit(':')
        .next()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}
fn images(entity: &Value) -> Vec<Image> {
    entity["decorations"]["visual_identity"]["cover"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|image| {
            let url = image["url"].as_str()?;
            let width = match image["size"].as_str() {
                Some("small") => 64,
                Some("default") => 300,
                Some("large") => 640,
                _ => 1280,
            };
            Some(Image {
                url: url.into(),
                width: Some(width),
                height: Some(width),
            })
        })
        .collect()
}
fn item(entity: &Value) -> Option<PlayableItem> {
    let decorations = &entity["decorations"];
    let duration_ms = decorations["playback"]["duration_ms"]
        .as_u64()
        .and_then(|ms| u32::try_from(ms).ok())
        .unwrap_or(0);
    let explicit = decorations["playback"]["content_ratings"]
        .as_array()
        .is_some_and(|ratings| ratings.iter().any(|rating| rating == "explicit"));
    match entity["entity_type"].as_str()? {
        "track" => {
            let parent = &decorations["parent"]["entity"];
            let artists = decorations["creators"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|creator| {
                    let entity = &creator["entity"];
                    ArtistRef {
                        id: id(entity),
                        name: name(entity),
                        uri: Some(uri(entity)),
                    }
                })
                .collect();
            Some(PlayableItem::Track(Track {
                id: id(entity),
                uri: uri(entity),
                name: name(entity),
                duration_ms,
                explicit,
                artists,
                album: Some(Album {
                    id: id(parent).unwrap_or_default(),
                    uri: uri(parent),
                    name: name(parent),
                    images: images(entity),
                    ..Default::default()
                }),
                ..Default::default()
            }))
        }
        "episode" => Some(PlayableItem::Episode(Episode {
            id: id(entity).unwrap_or_default(),
            uri: uri(entity),
            name: name(entity),
            duration_ms,
            explicit,
            images: images(entity),
            ..Default::default()
        })),
        _ => None,
    }
}
fn position_ms(position: &Value, delay_ms: u32) -> Option<u32> {
    let position_ms = position["position_ms"].as_u64()?;
    let at = position["timestamp_ms"].as_u64().unwrap_or(0);
    let speed = position["speed"].as_f64().unwrap_or(0.0).clamp(0.0, 4.0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64;
    let elapsed = if at == 0 {
        0
    } else {
        now_ms.saturating_sub(at)
    };
    let advanced = position_ms.saturating_add((elapsed as f64 * speed) as u64);
    let heard = if speed > 0.0 {
        advanced.saturating_sub(u64::from(delay_ms))
    } else {
        advanced
    };
    Some(heard.min(u32::MAX as u64) as u32)
}

/// An omitted or malformed flag leaves startup authentication unknown.
pub(super) fn reported_login(message: &Value) -> Option<bool> {
    (message["type"] == "auth_state")
        .then(|| message["logged_in"].as_bool())
        .flatten()
}

pub(super) fn event_position(message: &Value) -> Option<u32> {
    position_ms(&message["position"], 0).or_else(|| position_ms(message, 0))
}

/// Soloist uses a Web API placeholder for a list of songs without a context.
fn parse_context_uri(raw: &str) -> Option<String> {
    let uri = crate::link::canonical_context_uri(raw);
    (!uri.is_empty() && uri != "spotify:webapi" && !uri.starts_with("spotify:webapi:"))
        .then_some(uri)
}

/// Soloist sends partial events between full playback states.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct OutputPlayback {
    pub uri: Option<String>,
    pub context_uri: Option<String>,
    pub position_ms: Option<u32>,
    pub playing: bool,
}

#[cfg(any(windows, test))]
impl OutputPlayback {
    pub fn observe(&mut self, message: &Value) {
        if message["is_active"] == false {
            *self = Self::default();
            return;
        }
        self.observe_fields(message);
    }

    fn observe_fields(&mut self, message: &Value) {
        if let Some(context) = message.get("context") {
            self.context_uri = context["uri"].as_str().and_then(parse_context_uri);
        } else if message["type"] == "playback_state" && message["is_active"] != false {
            // A transiently inactive snapshot during freeze can omit the last context.
            self.context_uri = None;
        }
        if message.get("item").is_some() {
            let next = message["item"]["uri"]
                .as_str()
                .filter(|uri| !uri.is_empty())
                .map(str::to_owned);
            if next.is_some() && next != self.uri {
                self.position_ms = None;
                self.uri = next;
            }
        }
        if let Some(position) = event_position(message) {
            self.position_ms = Some(position);
        }
        if let Some(status) = message["status"].as_str() {
            self.playing = matches!(status, "playing" | "buffering");
        }
    }

    /// A separate socket prevents a queued state from before the pause being
    /// mistaken for the answer. Keep the last event if the child is unresponsive
    /// or transiently reports `is_active: false` right after pausing.
    pub async fn freeze(&mut self, port: u16) {
        async fn state(socket: &mut Socket) -> Result<Value> {
            send(socket, json!({"command":"get_state"})).await?;
            loop {
                let message = receive(socket).await?;
                if message["type"] == "playback_state" { return Ok(message); }
            }
        }
        let mut was_playing = self.playing;
        let _ = tokio::time::timeout(Duration::from_millis(800), async {
            let mut socket = connect(port).await?;
            if !was_playing {
                let snapshot = state(&mut socket).await?;
                self.observe_fields(&snapshot);
                was_playing = self.playing;
            }
            if was_playing {
                send(&mut socket, json!({"command":"pause"})).await?;
                let snapshot = state(&mut socket).await?;
                self.observe_fields(&snapshot);
            }
            Ok::<_, anyhow::Error>(())
        }).await;
        self.playing = was_playing;
    }
}

fn playback(state: &Value, mut device: Device, delay_ms: u32) -> Result<PlaybackState> {
    let active = state["is_active"]
        .as_bool()
        .context("Missing Soloist activity state")?;
    device.is_active = active;
    device.volume_percent = state["volume"].as_u64().map(|v| v.min(100) as u8);
    let context = &state["context"];
    Ok(PlaybackState {
        device: Some(device),
        item: item(&state["item"]),
        is_playing: active && state["status"] == "playing",
        buffering: active && state["status"] == "buffering",
        progress_ms: Some(position_ms(&state["position"], delay_ms).unwrap_or_default()),
        context: context["uri"]
            .as_str()
            .and_then(parse_context_uri)
            .map(|uri| crate::api::models::Context {
                uri,
                kind: context["entity_type"].as_str().unwrap_or_default().into(),
            }),
        repeat_state: state["options"]["repeat"].as_str().unwrap_or("off").into(),
        shuffle_state: state["options"]["shuffle"].as_bool().unwrap_or(false),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A moving position is ahead of what is heard by our queue's delay.
    #[test]
    fn a_playing_position_is_held_back_by_the_route_s_delay() {
        let state =
            json!({"is_active":true,"status":"playing","position":{"position_ms":2300,"speed":1}});
        let position = |delay| {
            playback(&state, Device::default(), delay)
                .unwrap()
                .progress_ms
        };
        assert_eq!(position(0), Some(2300));
        assert_eq!(position(70), Some(2230));
        assert_eq!(position(9000), Some(0));
    }

    #[test]
    fn documented_state_keeps_context_and_metadata() {
        let state = json!({"is_active":true,"status":"playing","volume":52,"position":{"position_ms":2300,"speed":0},"context":{"uri":"spotify:playlist:p","entity_type":"playlist"},"options":{"shuffle":true,"repeat":"track"},"item":{"uri":"spotify:track:t","entity_type":"track","decorations":{"identity":{"name":"Song"},"playback":{"duration_ms":123000},"creators":[{"entity":{"uri":"spotify:artist:a","decorations":{"identity":{"name":"Artist"}}}}]}}});
        let got = playback(
            &state,
            Device {
                id: Some("own".into()),
                ..Default::default()
            },
            70,
        )
        .unwrap();
        assert_eq!(got.progress_ms, Some(2300), "paused: nothing is queued");
        assert_eq!(got.context.unwrap().uri, "spotify:playlist:p");
        assert_eq!(got.item.unwrap().name(), "Song");
        assert_eq!(got.repeat_state, "track");
        assert!(got.shuffle_state);
        assert!(!got.buffering);

        let buffering_state = json!({"is_active":true,"status":"buffering","position":{"position_ms":0,"speed":0}});
        let buffering = playback(&buffering_state, Device::default(), 0).unwrap();
        assert!(!buffering.is_playing);
        assert!(buffering.buffering);
    }

    #[test]
    fn empty_and_placeholder_contexts_clear_the_previous_playlist() {
        for context in [
            json!(null),
            json!({"uri":null}),
            json!({"uri":""}),
            json!({"uri":"spotify:webapi"}),
            json!({"uri":"spotify:webapi:tracks"}),
        ] {
            let mut output = OutputPlayback::default();
            output.observe(&json!({"context":{"uri":"spotify:playlist:p"}}));
            let state = json!({"type":"playback_state","is_active":true,"context":context});
            output.observe(&state);
            assert_eq!(output.context_uri, None, "{state}");
            let parsed = playback(&state, Device::default(), 0).unwrap();
            assert!(parsed.context.is_none(), "{state}");
        }
    }

    #[test]
    fn omitted_context_survives_partial_events_until_a_full_state() {
        let mut output = OutputPlayback::default();
        output.observe(&json!({
            "context":{"uri":"spotify:user:owner:playlist:p?sessionId=abc"},
            "item":{"uri":"spotify:track:a"}
        }));
        output.observe(&json!({"type":"position_sync","position_ms":1000}));
        output.observe(&json!({"type":"playback_changed","status":"paused"}));
        output.observe(&json!({"type":"track_changed","item":{"uri":"spotify:track:b"}}));
        assert_eq!(output.context_uri.as_deref(), Some("spotify:playlist:p"));

        output.observe(&json!({"type":"context_changed","context":null}));
        assert_eq!(output.context_uri, None);

        output.observe(&json!({"context":{"uri":"spotify:playlist:p"}}));
        output.observe(&json!({"type":"playback_state","is_active":true}));
        assert_eq!(output.context_uri, None);
    }

    /// A list of songs plays with no context, as the Web API reports it, so
    /// the playlist it was started from keeps its playing row (#1425).
    #[test]
    fn a_list_of_songs_reports_no_context() {
        let state = json!({"is_active":true,"status":"playing","context":{"uri":"spotify:webapi:69mQf32PT0xDjXooR6bReG","entity_type":"unknown","decorations":{}}});
        let got = playback(&state, Device::default(), 0).unwrap();
        assert!(got.context.is_none());
    }
    #[tokio::test]
    async fn unbound_or_inactive_player_does_not_replace_remote_state() {
        let client = Client::default();
        client.listening(Some(12345));
        client.active(true);
        assert!(
            client
                .dispatch(&ApiRequest::PlaybackState { seq: 1 })
                .await
                .is_none()
        );
        client.bind(Some(Device::default()));
        client.active(false);
        assert!(
            client
                .dispatch(&ApiRequest::PlaybackState { seq: 1 })
                .await
                .is_none()
        );
    }
    fn remote(action: RemoteAction) -> ApiRequest {
        ApiRequest::Remote {
            action,
            device_id: Some("soloist".into()),
            play: None,
            position_ms: 0,
            percent: 50,
            flag: false,
            repeat: "off".into(),
        }
    }
    fn remote_play(play: crate::api::PlayRequest) -> ApiRequest {
        let mut request = remote(RemoteAction::Play);
        if let ApiRequest::Remote { play: slot, .. } = &mut request {
            *slot = Some(play);
        }
        request
    }

    #[test]
    fn a_song_on_its_own_goes_through_soloist_play_so_autoplay_follows_it() {
        let song = || crate::api::PlayRequest::tracks(vec!["spotify:track:one".into()]);
        // A search row, the same with its row named, and `play-uri` /
        // `play-search`, which ask for the track as its own context.
        for play in [
            song(),
            song().starting_at_index(0),
            song().starting_at_uri("spotify:track:one"),
            crate::api::PlayRequest::context("spotify:track:one"),
        ] {
            assert_eq!(
                commands(&remote_play(play.clone()), true).unwrap(),
                vec![json!({"command":"play", "uri":"spotify:track:one"})]
            );
            assert_eq!(
                shuffle_play_commands(&play, true).unwrap(),
                vec![
                    json!({"command":"set_shuffle", "enabled":true}),
                    json!({"command":"play", "uri":"spotify:track:one"}),
                ]
            );
            // With Autoplay off the song stops at its end, as before.
            assert!(commands(&remote_play(play.clone()), false).is_none());
            assert!(shuffle_play_commands(&play, false).is_none());
        }
        // Everything else keeps the Web API route: its context, its order,
        // the chosen row and a resumed position.
        for play in [
            // Offset-free album/playlist contexts route over Soloist WS in Spotifast Plus;
            // selected rows still keep the Web API route.
            crate::api::PlayRequest::context("spotify:album:album").starting_at_index(1),
            crate::api::PlayRequest::context("spotify:episode:episode"),
            crate::api::PlayRequest::context("spotify:track:one").starting_at_index(3),
            crate::api::PlayRequest {
                position_ms: 10_000,
                ..crate::api::PlayRequest::context("spotify:track:one")
            },
            crate::api::PlayRequest::tracks(vec![
                "spotify:track:one".into(),
                "spotify:track:two".into(),
            ]),
            crate::api::PlayRequest::tracks(vec!["spotify:episode:episode".into()]),
            crate::api::PlayRequest {
                position_ms: 10_000,
                ..song()
            },
            song().starting_at_uri("spotify:track:other"),
            song().starting_at_index(1),
        ] {
            assert!(commands(&remote_play(play.clone()), true).is_none());
            assert!(shuffle_play_commands(&play, true).is_none());
        }
    }

    /// The setting reaches the route through the client the backend keeps.
    #[test]
    fn the_client_follows_the_autoplay_setting() {
        let client = Client::default();
        assert!(client.autoplay());
        client.set_autoplay(false);
        assert!(!client.autoplay());
        client.set_autoplay(true);
        assert!(client.autoplay());
    }

    #[tokio::test]
    async fn acknowledgements_are_correlated_and_remote_errors_are_redacted() {
        for reject in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let message = socket.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(command["type"], "command");
                assert_eq!(command["command"], "pause");
                socket
                    .send(Message::Text(
                        json!({"type":"command_result", "command":"play"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                let result = if reject {
                    json!({"type":"error", "message":"private-server-detail"})
                } else {
                    json!({"type":"command_result", "command":"pause"})
                };
                socket
                    .send(Message::Text(result.to_string().into()))
                    .await
                    .unwrap();
            });
            let client = Client::default();
            client.listening(Some(port));
            client.bind(Some(Device {
                id: Some("soloist".into()),
                ..Default::default()
            }));
            let Some(ApiResponse::Remote { result, .. }) =
                client.dispatch(&remote(RemoteAction::Pause)).await
            else {
                panic!("command did not reach Soloist");
            };
            assert_eq!(result.is_err(), reject);
            if let Err(error) = result {
                assert!(!error.to_string().contains("private-server-detail"));
            }
            server.await.unwrap();
        }
    }
    #[tokio::test]
    async fn event_connection_recovers_after_soloist_drops_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream)
                .await
                .unwrap()
                .close(None)
                .await
                .unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"auth_state","logged_in":false})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });
        let mut socket = connect(port).await.unwrap();
        let (message, reconnected) = receive_reconnecting(&mut socket, port).await.unwrap();
        assert!(message.is_none());
        assert!(reconnected);
        let (message, reconnected) = receive_reconnecting(&mut socket, port).await.unwrap();
        let message = message.unwrap();
        assert_eq!(message["type"], "auth_state");
        assert!(!reconnected);
        server.await.unwrap();
    }
    #[tokio::test]
    async fn command_connection_recovers_after_soloist_drops_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(command["command"], "get_state");
        });
        let mut socket = connect(port).await.unwrap();
        socket.close(None).await.unwrap();
        assert!(
            send_reconnecting(&mut socket, port, json!({"command":"get_state"}))
                .await
                .unwrap()
        );
        server.await.unwrap();
    }
    #[tokio::test]
    async fn playlist_offsets_and_other_devices_keep_the_existing_route() {
        let client = Client::default();
        client.listening(Some(12345));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        let mut request = remote(RemoteAction::Play);
        if let ApiRequest::Remote { play, .. } = &mut request {
            *play = Some(crate::api::PlayRequest {
                context_uri: Some("spotify:playlist:original".into()),
                offset_position: Some(17),
                ..Default::default()
            });
        }
        assert!(client.dispatch(&request).await.is_none());
        let mut other = remote(RemoteAction::Pause);
        if let ApiRequest::Remote { device_id, .. } = &mut other {
            *device_id = Some("speaker".into());
        }
        assert!(client.dispatch(&other).await.is_none());
    }
    #[test]
    fn repeat_track_does_not_also_enable_context_repeat() {
        let mut request = remote(RemoteAction::Repeat);
        if let ApiRequest::Remote { repeat, .. } = &mut request {
            *repeat = "track".into();
        }
        assert_eq!(
            commands(&request, true).unwrap(),
            vec![
                json!({"command":"set_repeat_context","enabled":false}),
                json!({"command":"set_repeat_track","enabled":true})
            ]
        );
    }
    #[tokio::test]
    async fn a_transfer_during_a_queue_read_leaves_the_new_devices_queue_alone() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command = socket.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
            assert_eq!(command["command"], "get_state");
            socket
                .send(Message::Text(
                    json!({"type":"playback_state","is_active":false})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });
        let client = Client::default();
        client.listening(Some(port));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        client.active(true);
        assert!(
            client
                .dispatch(&ApiRequest::Queue { seq: 9 })
                .await
                .is_none()
        );
        server.await.unwrap();
    }
    #[test]
    fn only_an_explicit_auth_state_reports_logout() {
        assert_eq!(reported_login(&json!({"type":"auth_state"})), None);
        assert_eq!(
            reported_login(&json!({"type":"auth_state","logged_in":null})),
            None
        );
        assert_eq!(
            reported_login(&json!({"type":"playback_state","logged_in":false})),
            None
        );
        assert_eq!(
            reported_login(&json!({"type":"auth_state","logged_in":false})),
            Some(false)
        );
        assert_eq!(
            reported_login(&json!({"type":"auth_state","logged_in":true})),
            Some(true)
        );
    }

    #[tokio::test]
    async fn output_capture_preserves_pre_pause_intent_and_uses_the_frozen_clock() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for expected in ["pause", "get_state"] {
                let message = socket.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(command["command"], expected);
            }
            socket
                .send(Message::Text(
                    json!({"type":"playback_state", "status":"paused",
                        "item":{"uri":"spotify:track:a"}, "position":{"position_ms":42_050}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });
        let mut playback = OutputPlayback::default();
        playback.observe(&json!({"status":"playing","item":{"uri":"spotify:track:a"}}));
        playback.observe(&json!({"type":"position_sync","position_ms":40_000}));
        playback.freeze(port).await;
        server.await.unwrap();
        assert_eq!(playback.uri.as_deref(), Some("spotify:track:a"));
        assert_eq!(playback.position_ms, Some(42_050));
        assert!(playback.playing);
        let mut request = remote(RemoteAction::Play);
        if let ApiRequest::Remote { position_ms, .. } = &mut request {
            *position_ms = 42_050;
        }
        assert_eq!(
            commands(&request, true).unwrap(),
            vec![
                json!({"command":"seek","position_ms":42_050}),
                json!({"command":"play"})
            ]
        );
    }

    #[tokio::test]
    async fn single_uri_play_uses_soloist_ws_unless_offset_or_position_is_present() {
        let client = Client::default();
        client.listening(Some(12345));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        let mut single_track = remote(RemoteAction::Play);
        if let ApiRequest::Remote { play, .. } = &mut single_track {
            *play = Some(crate::api::PlayRequest::tracks(vec![
                "spotify:track:only".into(),
            ]));
        }
        assert_eq!(
            commands(&single_track, true).unwrap(),
            vec![json!({"command":"play","uri":"spotify:track:only"})]
        );
        let mut plain_context = remote(RemoteAction::Play);
        if let ApiRequest::Remote { play, .. } = &mut plain_context {
            *play = Some(crate::api::PlayRequest::context("spotify:album:a"));
        }
        assert_eq!(
            commands(&plain_context, true).unwrap(),
            vec![json!({"command":"play","uri":"spotify:album:a"})]
        );
        let mut resumed_track = remote(RemoteAction::Play);
        if let ApiRequest::Remote { play, .. } = &mut resumed_track {
            let mut pr = crate::api::PlayRequest::tracks(vec!["spotify:episode:e".into()]);
            pr.position_ms = 12_000;
            *play = Some(pr);
        }
        assert!(commands(&resumed_track, true).is_none());
    }
    #[tokio::test]
    async fn persistent_command_socket_reuses_and_recovers_on_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = tokio::spawn(async move {
            // Connection 1 handles two RPCs on the same socket, then closes.
            let (stream, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for expected in ["pause", "skip_next"] {
                let msg = socket.next().await.unwrap().unwrap();
                let cmd: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(cmd["command"], expected);
                socket
                    .send(Message::Text(
                        json!({"type":"command_result","command":expected})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            let _ = socket.close(None).await;

            // Connection 2 accepts after the pooled connection dropped.
            let (stream, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let msg = socket.next().await.unwrap().unwrap();
            let cmd: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(cmd["command"], "play");
            socket
                .send(Message::Text(
                    json!({"type":"command_result","command":"play"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });

        let client = Client::default();
        client.listening(Some(port));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        assert!(matches!(
            client.dispatch(&remote(RemoteAction::Pause)).await,
            Some(ApiResponse::Remote { result: Ok(()), .. })
        ));
        assert!(matches!(
            client.dispatch(&remote(RemoteAction::Next)).await,
            Some(ApiResponse::Remote { result: Ok(()), .. })
        ));
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        // Give server loop a brief moment to close conn 1 cleanly before next RPC.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(matches!(
            client.dispatch(&remote(RemoteAction::Play)).await,
            Some(ApiResponse::Remote { result: Ok(()), .. })
        ));
        server.await.unwrap();
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
    }

    /// Sends one frame as Soloist does, to the command socket.
    async fn push<S>(socket: &mut WebSocketStream<S>, body: Value)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        socket
            .send(Message::Text(body.to_string().into()))
            .await
            .unwrap();
    }

    /// Waits until everything pushed up to `marker` has reached this side of
    /// the idle command socket, without reading any of it.
    async fn delivered(client: &Client, marker: &str) {
        let conn = client.conn.lock().await;
        let MaybeTlsStream::Plain(stream) = conn.as_ref().unwrap().1.get_ref() else {
            panic!("the local API is not encrypted");
        };
        let mut seen = vec![0; 64 * 1024];
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let len = stream.peek(&mut seen).await.unwrap();
                if String::from_utf8_lossy(&seen[..len]).contains(marker) {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the broadcasts arrive");
    }

    /// Soloist broadcasts on every socket and answers without request ids, so
    /// a broadcast nobody has read must not be taken for a later answer.
    #[tokio::test]
    async fn a_reused_command_socket_never_answers_with_an_earlier_broadcast() {
        let state = |position: u32| {
            json!({"type":"playback_state","is_active":true,"status":"playing",
                "position":{"position_ms":position,"speed":0}})
        };
        let queue = |uri: &str| {
            json!({"type":"queue_changed","upcoming":[
                {"item":{"uri":uri,"entity_type":"track"}}]})
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // The client asks for broadcasts once its answer is in, so none of
        // them can be read along with that answer.
        let (broadcast, mut asked) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            push(&mut socket, json!({"type":"auth_state","logged_in":true})).await;
            push(&mut socket, state(1)).await;
            for answer in [
                state(1_000),
                state(2_000),
                state(3_000),
                queue("spotify:track:fresh"),
            ] {
                let message = socket.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(
                    command["command"],
                    if answer["type"] == "queue_changed" {
                        "get_queue"
                    } else {
                        "get_state"
                    }
                );
                push(&mut socket, answer).await;
                let Some(marker) = asked.recv().await else {
                    return;
                };
                for position in [11, 12, 13] {
                    push(&mut socket, state(position)).await;
                    push(&mut socket, queue("spotify:track:stale")).await;
                }
                push(&mut socket, json!({"type":marker})).await;
            }
        });

        let client = Client::default();
        client.listening(Some(port));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        client.active(true);
        let position = async || match client
            .dispatch(&ApiRequest::PlaybackState { seq: 1 })
            .await
        {
            Some(ApiResponse::PlaybackState {
                result: Ok(Some(state)),
                ..
            }) => state.progress_ms,
            _ => panic!("Soloist answers"),
        };
        // The greeting is as fresh as the socket, so it may answer the first.
        assert!(matches!(position().await, Some(1 | 1_000)));
        broadcast.send("flushed_1").unwrap();
        delivered(&client, "flushed_1").await;
        assert_eq!(position().await, Some(2_000));
        broadcast.send("flushed_2").unwrap();
        delivered(&client, "flushed_2").await;
        assert_eq!(position().await, Some(3_000));
        broadcast.send("flushed_3").unwrap();
        delivered(&client, "flushed_3").await;
        let queue = client
            .rpc(
                port,
                json!({"command":"get_queue","limit":0}),
                Some("queue_changed"),
            )
            .await
            .unwrap();
        assert_eq!(queue["upcoming"][0]["item"]["uri"], "spotify:track:fresh");
        drop(broadcast);
        server.await.unwrap();
    }

    /// A socket found closed while it is being read out is replaced before
    /// the command goes, so the command reaches Soloist exactly once.
    #[tokio::test]
    async fn a_closed_command_socket_is_replaced_before_the_command_is_sent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close, asked) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut old = tokio_tungstenite::accept_async(stream).await.unwrap();
            old.next().await.unwrap().unwrap();
            push(&mut old, json!({"type":"command_result","command":"pause"})).await;
            asked.await.unwrap();
            push(
                &mut old,
                json!({"type":"command_result","command":"skip_next"}),
            )
            .await;
            push(&mut old, json!({"type":"last_words"})).await;
            old.close(None).await.unwrap();

            let (stream, _) = listener.accept().await.unwrap();
            let mut new = tokio_tungstenite::accept_async(stream).await.unwrap();
            let message = new.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(command["command"], "skip_next");
            push(
                &mut new,
                json!({"type":"command_result","command":"skip_next"}),
            )
            .await;
            // What the old socket still delivers: a command, had one been sent.
            let mut late = Vec::new();
            while let Some(Ok(message)) = old.next().await {
                if message.is_text() {
                    late.push(message);
                }
            }
            late
        });

        let client = Client::default();
        client.listening(Some(port));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        assert!(matches!(
            client.dispatch(&remote(RemoteAction::Pause)).await,
            Some(ApiResponse::Remote { result: Ok(()), .. })
        ));
        close.send(()).unwrap();
        delivered(&client, "last_words").await;
        assert!(matches!(
            client.dispatch(&remote(RemoteAction::Next)).await,
            Some(ApiResponse::Remote { result: Ok(()), .. })
        ));
        let late = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the command goes to a new socket")
            .unwrap();
        assert!(late.is_empty(), "sent once, not twice");
    }

    #[tokio::test]
    async fn skip_command_is_not_resent_if_socket_drops_after_send() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(command["command"], "pause");
            push(
                &mut socket,
                json!({"type":"command_result","command":"pause"}),
            )
            .await;

            let message = socket.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(command["command"], "skip_next");
            drop(socket);

            tokio::select! {
                biased;
                _ = listener.accept() => true,
                _ = finished => false,
            }
        });

        let client = Client::default();
        client.listening(Some(port));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            ..Default::default()
        }));
        assert!(matches!(
            client.dispatch(&remote(RemoteAction::Pause)).await,
            Some(ApiResponse::Remote { result: Ok(()), .. })
        ));
        let result = client.dispatch(&remote(RemoteAction::Next)).await;
        let _ = done.send(());
        assert!(matches!(
            result,
            Some(ApiResponse::Remote { result: Err(_), .. })
        ));
        assert!(!server.await.unwrap(), "skip opened a second connection");
    }

    #[tokio::test]
    async fn shuffle_play_routes_plain_context_over_soloist_ws_and_retries_restricted_shuffle() {
        for initial_error in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut seen = Vec::new();
                let expected = if initial_error { 3 } else { 2 };
                for idx in 0..expected {
                    let msg = socket.next().await.unwrap().unwrap();
                    let cmd: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    let name = cmd["command"].as_str().unwrap().to_string();
                    seen.push((name.clone(), cmd));
                    let reply = if initial_error && idx == 0 {
                        json!({"type":"error","command":name})
                    } else {
                        json!({"type":"command_result","command":name})
                    };
                    socket
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .unwrap();
                }
                seen
            });

            let client = Client::default();
            client.listening(Some(port));
            client.bind(Some(Device {
                id: Some("soloist".into()),
                ..Default::default()
            }));
            let req = ApiRequest::ShufflePlay {
                device_id: Some("soloist".into()),
                play: crate::api::PlayRequest::context("spotify:playlist:mix"),
                shuffle: true,
            };
            assert!(matches!(
                client.dispatch(&req).await,
                Some(ApiResponse::Remote {
                    action: RemoteAction::Play,
                    result: Ok(()),
                })
            ));
            let seen = server.await.unwrap();
            if initial_error {
                assert_eq!(seen[0].0, "set_shuffle");
                assert_eq!(seen[1].0, "play");
                assert_eq!(seen[1].1["uri"], "spotify:playlist:mix");
                assert_eq!(seen[2].0, "set_shuffle");
            } else {
                assert_eq!(seen[0].0, "set_shuffle");
                assert_eq!(seen[1].0, "play");
                assert_eq!(seen[1].1["uri"], "spotify:playlist:mix");
            }

            let mut offset_play = crate::api::PlayRequest::context("spotify:playlist:mix");
            offset_play.offset_position = Some(2);
            let offset_req = ApiRequest::ShufflePlay {
                device_id: Some("soloist".into()),
                play: offset_play,
                shuffle: true,
            };
            assert!(client.dispatch(&offset_req).await.is_none());
        }
    }

    #[tokio::test]
    async fn inactive_soloist_replaces_stale_cloud_playing_state_with_local_truth() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let msg = socket.next().await.unwrap().unwrap();
            let cmd: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(cmd["command"], "get_state");
            socket
                .send(Message::Text(
                    json!({
                        "type": "playback_state",
                        "is_active": false,
                        "status": "paused",
                        "volume": 70,
                        "item": {
                            "uri": "spotify:track:kept",
                            "entity_type": "track",
                            "decorations": {
                                "identity": { "name": "Kept" },
                                "playback": { "duration_ms": 200_000 }
                            }
                        },
                        "position": { "position_ms": 1_843, "timestamp_ms": 0, "speed": 0.0 }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });

        let client = Client::default();
        client.listening(Some(port));
        let own = Device {
            id: Some("soloist".into()),
            name: "Soloist".into(),
            is_active: true,
            ..Default::default()
        };
        client.bind(Some(own.clone()));

        // Stale cloud Web API snapshot from before the restart claims playing at 48.4s.
        let mut state = Some(PlaybackState {
            device: Some(own),
            is_playing: true,
            progress_ms: Some(48_403),
            ..Default::default()
        });
        client.reconcile_inactive_playback(&mut state).await;
        server.await.unwrap();

        let reconciled = state.expect("local state preserved");
        assert!(!reconciled.is_playing);
        assert!(!reconciled.device.as_ref().unwrap().is_active);
        assert_eq!(reconciled.progress_ms, Some(1_843));
        assert_eq!(
            reconciled.item.as_ref().map(|item| item.uri()),
            Some("spotify:track:kept")
        );

        // Another device's cloud state is left untouched without hitting Soloist.
        let mut other = Some(PlaybackState {
            device: Some(Device {
                id: Some("phone".into()),
                name: "Phone".into(),
                is_active: true,
                ..Default::default()
            }),
            is_playing: true,
            progress_ms: Some(12_000),
            ..Default::default()
        });
        client.reconcile_inactive_playback(&mut other).await;
        assert!(other.as_ref().unwrap().is_playing);
        assert_eq!(other.as_ref().unwrap().progress_ms, Some(12_000));
    }

    #[tokio::test]
    async fn inactive_soloist_populates_retained_state_when_cloud_returns_none() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let msg = socket.next().await.unwrap().unwrap();
            let cmd: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(cmd["command"], "get_state");
            socket
                .send(Message::Text(
                    json!({
                        "type": "playback_state",
                        "is_active": false,
                        "status": "paused",
                        "volume": 65,
                        "context": { "uri": "spotify:playlist:pl1", "entity_type": "playlist" },
                        "item": {
                            "uri": "spotify:track:retained",
                            "entity_type": "track",
                            "decorations": {
                                "identity": { "name": "Retained" },
                                "playback": { "duration_ms": 180_000 }
                            }
                        },
                        "position": { "position_ms": 12_000, "timestamp_ms": 0, "speed": 0.0 }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });

        let client = Client::default();
        client.listening(Some(port));
        client.bind(Some(Device {
            id: Some("soloist".into()),
            name: "Soloist".into(),
            ..Default::default()
        }));

        let mut state: Option<PlaybackState> = None;
        client.reconcile_inactive_playback(&mut state).await;
        server.await.unwrap();
        let reconciled = state.expect("local retained state must fill empty cloud response");
        assert!(!reconciled.is_playing);
        assert_eq!(
            reconciled.item.as_ref().map(|item| item.uri()),
            Some("spotify:track:retained")
        );
        assert_eq!(
            reconciled.context.as_ref().map(|c| c.uri.as_str()),
            Some("spotify:playlist:pl1")
        );
    }

    #[tokio::test]
    async fn output_freeze_preserves_context_and_track_even_if_post_pause_is_inactive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for expected in ["pause", "get_state"] {
                let message = socket.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(command["command"], expected);
            }
            socket
                .send(Message::Text(
                    json!({
                        "type": "playback_state",
                        "is_active": false,
                        "status": "paused",
                        "item": null,
                        "position": { "position_ms": 51_200 }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });
        let mut playback = OutputPlayback::default();
        playback.observe(&json!({
            "status": "playing",
            "context": { "uri": "spotify:playlist:pl1?sessionId=abc" },
            "item": { "uri": "spotify:track:a" }
        }));
        playback.observe(&json!({ "type": "position_sync", "position_ms": 50_000 }));
        playback.freeze(port).await;
        server.await.unwrap();
        assert_eq!(playback.uri.as_deref(), Some("spotify:track:a"));
        assert_eq!(playback.context_uri.as_deref(), Some("spotify:playlist:pl1"));
        assert_eq!(playback.position_ms, Some(51_200));
        assert!(playback.playing);
    }
}
