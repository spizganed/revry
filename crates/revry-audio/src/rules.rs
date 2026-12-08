//! Track routing: the tracks, the user rules and the pure classifier.

use serde::{Deserialize, Serialize};

use crate::graph::{NodeInfo, NodeKind};

/// One logical audio track of a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Track {
    /// Track 1: the focused game or app.
    Game,
    /// Track 2: voice chat (Discord, TeamSpeak, Mumble).
    Comms,
    /// Track 3: the microphone.
    Mic,
    /// Track 4: browsers, music players, notifications.
    Background,
}

impl Track {
    /// All tracks in file order.
    pub const ALL: [Track; 4] = [Track::Game, Track::Comms, Track::Mic, Track::Background];

    /// The track title in the container.
    pub fn title(self) -> &'static str {
        match self {
            Track::Game => "Game",
            Track::Comms => "Comms",
            Track::Mic => "Mic",
            Track::Background => "Background",
        }
    }
}

/// User routing rules. A pattern matches an app when the lowercase
/// process binary or application name is equal to the pattern, or starts
/// with the pattern followed by a character that is not a letter or digit
/// (`firefox` matches `firefox-bin` and `Firefox Nightly`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingRules {
    /// `false` puts all app streams into the `Game` track. The microphone
    /// stays in its own track.
    pub split: bool,
    /// Apps that always go to `Game`. This list wins over all other lists.
    pub game: Vec<String>,
    pub comms: Vec<String>,
    pub background: Vec<String>,
}

impl Default for RoutingRules {
    fn default() -> Self {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect();
        Self {
            split: true,
            game: Vec::new(),
            comms: v(&[
                "discord",
                "vesktop",
                "webcord",
                "armcord",
                "teamspeak",
                "ts3client",
                "teamspeak3",
                "mumble",
            ]),
            background: v(&[
                "firefox",
                "librewolf",
                "chromium",
                "chrome",
                "google-chrome",
                "brave",
                "vivaldi",
                "opera",
                "zen",
                "epiphany",
                "spotify",
                "rhythmbox",
                "vlc",
                "mpv",
                "elisa",
                "strawberry",
                "gnome-shell",
                "plasmashell",
                "notify-send",
                "canberra-gtk-play",
                "speech-dispatcher",
            ]),
        }
    }
}

impl RoutingRules {
    /// The tracks this rule set writes, in file order.
    pub fn tracks(&self) -> Vec<Track> {
        if self.split {
            Track::ALL.to_vec()
        } else {
            vec![Track::Game, Track::Mic]
        }
    }
}

/// Audio settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Opus bitrate of each track in kbit/s.
    pub bitrate_kbps: u32,
    pub routing: RoutingRules,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            bitrate_kbps: 128,
            routing: RoutingRules::default(),
        }
    }
}

/// True when `pattern` matches `name` (see [`RoutingRules`]).
fn matches(pattern: &str, name: &str) -> bool {
    let p = pattern.to_lowercase();
    let n = name.to_lowercase();
    // Process binaries can come with a path.
    let n = n.rsplit('/').next().unwrap_or(&n);
    if p.is_empty() {
        return false;
    }
    n == p
        || n.strip_prefix(p.as_str())
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| !c.is_alphanumeric())
}

fn any_match(list: &[String], node: &NodeInfo) -> bool {
    let names = [node.binary.as_deref(), node.app_name.as_deref()];
    list.iter()
        .any(|p| names.iter().flatten().any(|n| matches(p, n)))
}

/// The track of one node, or `None` when Revry does not capture it.
///
/// - A source goes to `Mic` only when it is the default source.
/// - With `split` off, every app stream goes to `Game`.
/// - Else the order is: `game` list, `comms` list, `background` list,
///   the focused app, then `Background` for all other streams.
///
/// The `background` list wins over focus: a focused browser stays in
/// `Background`. Add it to `game` to record it as the game.
pub fn classify(node: &NodeInfo, rules: &RoutingRules, focused_app: Option<&str>) -> Option<Track> {
    match node.kind {
        NodeKind::Source { is_default } => is_default.then_some(Track::Mic),
        NodeKind::AppOutput => {
            if !rules.split || any_match(&rules.game, node) {
                return Some(Track::Game);
            }
            if any_match(&rules.comms, node) {
                return Some(Track::Comms);
            }
            if any_match(&rules.background, node) {
                return Some(Track::Background);
            }
            let focused = focused_app.is_some_and(|f| {
                [node.binary.as_deref(), node.app_name.as_deref()]
                    .iter()
                    .flatten()
                    .any(|n| matches(f, n))
            });
            Some(if focused {
                Track::Game
            } else {
                Track::Background
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(binary: &str, name: &str) -> NodeInfo {
        NodeInfo {
            id: 1,
            serial: 10,
            node_name: String::new(),
            kind: NodeKind::AppOutput,
            app_name: Some(name.into()),
            binary: Some(binary.into()),
        }
    }

    fn source(is_default: bool) -> NodeInfo {
        NodeInfo {
            id: 2,
            serial: 20,
            node_name: "alsa_input.usb".into(),
            kind: NodeKind::Source { is_default },
            app_name: None,
            binary: None,
        }
    }

    #[test]
    fn default_rules() {
        let r = RoutingRules::default();
        assert_eq!(
            classify(&app("Discord", "WEBRTC VoiceEngine"), &r, None),
            Some(Track::Comms)
        );
        assert_eq!(
            classify(&app("ts3client_linux_amd64", "TeamSpeak3"), &r, None),
            Some(Track::Comms)
        );
        assert_eq!(
            classify(&app("firefox-bin", "Firefox"), &r, None),
            Some(Track::Background)
        );
        assert_eq!(
            classify(&app("/opt/spotify/spotify", "spotify"), &r, None),
            Some(Track::Background)
        );
        assert_eq!(
            classify(&app("cs2", "cs2"), &r, Some("cs2")),
            Some(Track::Game)
        );
        // Not focused, not listed: background.
        assert_eq!(
            classify(&app("cs2", "cs2"), &r, None),
            Some(Track::Background)
        );
        // A prefix that runs into a letter does not match.
        assert_eq!(
            classify(&app("chromeless", "x"), &r, Some("chromeless")),
            Some(Track::Game)
        );
    }

    #[test]
    fn focus_does_not_beat_lists() {
        let r = RoutingRules::default();
        assert_eq!(
            classify(&app("discord", "Discord"), &r, Some("discord")),
            Some(Track::Comms)
        );
        assert_eq!(
            classify(&app("firefox", "Firefox"), &r, Some("firefox")),
            Some(Track::Background)
        );
    }

    #[test]
    fn game_list_wins() {
        let r = RoutingRules {
            game: vec!["firefox".into()],
            ..RoutingRules::default()
        };
        assert_eq!(
            classify(&app("firefox", "Firefox"), &r, None),
            Some(Track::Game)
        );
    }

    #[test]
    fn sources() {
        let r = RoutingRules::default();
        assert_eq!(classify(&source(true), &r, None), Some(Track::Mic));
        assert_eq!(classify(&source(false), &r, None), None);
    }

    #[test]
    fn split_off() {
        let r = RoutingRules {
            split: false,
            ..RoutingRules::default()
        };
        assert_eq!(
            classify(&app("discord", "Discord"), &r, None),
            Some(Track::Game)
        );
        assert_eq!(classify(&source(true), &r, None), Some(Track::Mic));
        assert_eq!(r.tracks(), vec![Track::Game, Track::Mic]);
    }

    #[test]
    fn config_toml_defaults() {
        let c: AudioConfig = toml::from_str("[routing]\nsplit = false\n").unwrap();
        assert_eq!(c.bitrate_kbps, 128);
        assert!(!c.routing.split);
        assert!(c.routing.comms.contains(&"mumble".to_string()));
        let c: AudioConfig = toml::from_str("bitrate_kbps = 96\n").unwrap();
        assert_eq!(c.bitrate_kbps, 96);
        assert!(c.routing.split);
    }
}
