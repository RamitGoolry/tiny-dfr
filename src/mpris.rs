use anyhow::{Context, Result};
use std::collections::HashMap;
use zbus::{
    blocking::{fdo::DBusProxy, Connection, Proxy},
    zvariant::{OwnedObjectPath, OwnedValue},
};

const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

#[derive(Clone, Debug, Default)]
pub(crate) struct MediaState {
    pub(crate) player: String,
    pub(crate) track_id: String,
    pub(crate) status: String,
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) art_url: String,
    pub(crate) length_us: f64,
    pub(crate) position_us: f64,
    pub(crate) rate: f64,
}

pub(crate) struct MprisClient {
    conn: Option<Connection>,
    active_player: Option<String>,
    active_track_id: Option<String>,
}

impl MprisClient {
    pub(crate) fn new() -> MprisClient {
        let conn = Connection::session()
            .inspect_err(|e| eprintln!("mpris: failed to connect to session bus: {e}"))
            .ok();
        MprisClient {
            conn,
            active_player: None,
            active_track_id: None,
        }
    }

    /// Pick the player to surface. `prefer` is a bus-name prefix (e.g. the
    /// focused app's MPRIS name); a preferred player wins whenever it has a
    /// loaded track, even paused and without art.
    pub(crate) fn refresh(&mut self, prefer: Option<&str>) -> Result<Option<MediaState>> {
        let Some(conn) = &self.conn else {
            return Ok(None);
        };
        let dbus = DBusProxy::new(conn).context("creating DBus proxy")?;
        let names = dbus.list_names().context("listing DBus names")?;
        let states: Vec<MediaState> = names
            .into_iter()
            .map(|name| name.to_string())
            .filter(|name| name.starts_with("org.mpris.MediaPlayer2."))
            .filter_map(|player| read_player(conn, &player).ok())
            .collect();

        let selected = select_player(states, prefer);
        self.active_player = selected.as_ref().map(|state| state.player.clone());
        self.active_track_id = selected
            .as_ref()
            .filter(|state| !state.track_id.is_empty())
            .map(|state| state.track_id.clone());
        Ok(selected)
    }

    pub(crate) fn previous(&self) -> Result<()> {
        self.call_active("Previous")
    }

    pub(crate) fn play_pause(&self) -> Result<()> {
        self.call_active("PlayPause")
    }

    pub(crate) fn next(&self) -> Result<()> {
        self.call_active("Next")
    }

    pub(crate) fn seek(&self, position_us: f64) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let Some(player) = &self.active_player else {
            return Ok(());
        };
        let Some(track_id) = &self.active_track_id else {
            return Ok(());
        };
        let track_id = OwnedObjectPath::try_from(track_id.as_str())?;
        let proxy = player_proxy(conn, player)?;
        proxy.call::<_, _, ()>("SetPosition", &(track_id, position_us.max(0.0) as i64))?;
        Ok(())
    }

    /// Seek the active player relative to its current position.
    pub(crate) fn seek_by(&self, offset_us: f64) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let Some(player) = &self.active_player else {
            return Ok(());
        };
        let proxy = player_proxy(conn, player)?;
        proxy.call::<_, _, ()>("Seek", &(offset_us as i64,))?;
        Ok(())
    }

    pub(crate) fn set_rate(&self, rate: f64) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let Some(player) = &self.active_player else {
            return Ok(());
        };
        let proxy = player_proxy(conn, player)?;
        proxy.set_property("Rate", rate)?;
        Ok(())
    }

    fn call_active(&self, method: &str) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let Some(player) = &self.active_player else {
            return Ok(());
        };
        let proxy = player_proxy(conn, player)?;
        proxy.call::<_, _, ()>(method, &())?;
        Ok(())
    }
}

/// Choose which player to surface: a preferred player with a loaded track, else
/// the first `Playing` one, else the first paused one with art and a length.
fn select_player(states: Vec<MediaState>, prefer: Option<&str>) -> Option<MediaState> {
    let mut playing = None;
    let mut preferred = None;
    let mut fallback = None;
    for state in states {
        let has_track = !state.title.is_empty() || state.length_us > 0.0;
        if preferred.is_none()
            && has_track
            && prefer.is_some_and(|prefix| state.player.starts_with(prefix))
        {
            preferred = Some(state);
        } else if playing.is_none() && state.status == "Playing" {
            playing = Some(state);
        } else if fallback.is_none() && !state.art_url.is_empty() && state.length_us > 0.0 {
            fallback = Some(state);
        }
    }
    preferred.or(playing).or(fallback)
}

fn player_proxy(conn: &Connection, player: &str) -> Result<Proxy<'static>> {
    Proxy::new_owned(
        conn.clone(),
        player.to_string(),
        MPRIS_PATH.to_string(),
        PLAYER_IFACE.to_string(),
    )
    .context("creating MPRIS player proxy")
}

fn read_player(conn: &Connection, player: &str) -> Result<MediaState> {
    let proxy = player_proxy(conn, player)?;
    let status: String = proxy.get_property("PlaybackStatus").unwrap_or_default();
    let position_us: i64 = proxy.get_property("Position").unwrap_or_default();
    let rate: f64 = proxy.get_property("Rate").unwrap_or(1.0);
    let metadata: HashMap<String, OwnedValue> = proxy.get_property("Metadata").unwrap_or_default();
    let track_id = metadata
        .get("mpris:trackid")
        .and_then(|value| OwnedObjectPath::try_from(value.clone()).ok())
        .map(|path| path.to_string())
        .unwrap_or_default();
    let title = metadata
        .get("xesam:title")
        .and_then(|value| String::try_from(value.clone()).ok())
        .unwrap_or_default();
    // xesam:artist is a list; join the names.
    let artist = metadata
        .get("xesam:artist")
        .and_then(|value| Vec::<String>::try_from(value.clone()).ok())
        .map(|names| names.join(", "))
        .or_else(|| metadata.get("xesam:artist").and_then(|value| String::try_from(value.clone()).ok()))
        .unwrap_or_default();
    let art_url = metadata
        .get("mpris:artUrl")
        .and_then(|value| String::try_from(value.clone()).ok())
        .unwrap_or_default();
    let length_us = metadata
        .get("mpris:length")
        .and_then(|value| i64::try_from(value.clone()).ok())
        .unwrap_or_default();

    Ok(MediaState {
        player: player.to_string(),
        track_id,
        status,
        title,
        artist,
        art_url,
        length_us: length_us.max(0) as f64,
        position_us: position_us.max(0) as f64,
        rate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(player: &str, status: &str, art: &str, length_us: f64) -> MediaState {
        MediaState {
            player: player.to_string(),
            status: status.to_string(),
            title: "t".to_string(),
            artist: String::new(),
            art_url: art.to_string(),
            length_us,
            rate: 1.0,
            ..MediaState::default()
        }
    }

    #[test]
    fn prefers_focused_player_even_when_paused_without_art() {
        let states = vec![
            state(
                "org.mpris.MediaPlayer2.spotify",
                "Playing",
                "file:///a.png",
                1.0,
            ),
            state("org.mpris.MediaPlayer2.vlc.instance42", "Paused", "", 1.0),
        ];
        let picked = select_player(states, Some("org.mpris.MediaPlayer2.vlc")).unwrap();
        assert_eq!(picked.player, "org.mpris.MediaPlayer2.vlc.instance42");
    }

    #[test]
    fn preferred_player_without_track_falls_back_to_playing() {
        let mut idle = state("org.mpris.MediaPlayer2.vlc", "Stopped", "", 0.0);
        idle.title.clear();
        let states = vec![
            idle,
            state("org.mpris.MediaPlayer2.spotify", "Playing", "", 1.0),
        ];
        let picked = select_player(states, Some("org.mpris.MediaPlayer2.vlc")).unwrap();
        assert_eq!(picked.player, "org.mpris.MediaPlayer2.spotify");
    }

    #[test]
    fn without_preference_paused_player_needs_art() {
        let states = vec![state("org.mpris.MediaPlayer2.vlc", "Paused", "", 1.0)];
        assert!(select_player(states, None).is_none());
    }
}
