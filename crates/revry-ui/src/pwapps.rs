//! The apps that play sound now, and the audio track each one goes to.
//!
//! The UI runs `pw-dump` (part of PipeWire) and reads its JSON, so the list
//! works before the daemon runs (first launch). The track comes from the
//! same classifier as the daemon (`revry_audio::classify`).

use std::process::{Command, Stdio};

use revry_audio::{NodeInfo, NodeKind, RoutingRules, Track, classify};
use serde_json::Value;

/// Where an app goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    /// A fixed track from the rules.
    Track(Track),
    /// Game while the app has the focus, else Background.
    Focus,
}

impl Route {
    pub fn label(self) -> &'static str {
        match self {
            Self::Track(t) => t.title(),
            Self::Focus => "Game when in focus",
        }
    }
}

/// One app that plays sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioApp {
    pub name: String,
    /// The process binary, as PipeWire reports it.
    pub binary: Option<String>,
    pub route: Route,
}

/// Read the app output streams from `pw-dump` JSON. One entry for each
/// app name, sorted by name.
pub fn parse(json: &str, split: bool) -> Result<Vec<AudioApp>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("cannot read pw-dump: {e}"))?;
    let rules = RoutingRules {
        split,
        ..RoutingRules::default()
    };
    let mut apps: Vec<AudioApp> = Vec::new();
    for obj in v.as_array().into_iter().flatten() {
        if obj.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(props) = obj.pointer("/info/props") else {
            continue;
        };
        let text = |k: &str| props.get(k).and_then(Value::as_str).map(str::to_string);
        if text("media.class").as_deref() != Some("Stream/Output/Audio") {
            continue;
        }
        let node = NodeInfo {
            id: obj.get("id").and_then(Value::as_u64).unwrap_or(0) as u32,
            serial: props
                .get("object.serial")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            node_name: text("node.name").unwrap_or_default(),
            kind: NodeKind::AppOutput,
            app_name: text("application.name"),
            binary: text("application.process.binary"),
        };
        let Some(name) = node
            .app_name
            .clone()
            .or_else(|| node.binary.clone())
            .filter(|n| !n.trim().is_empty())
        else {
            continue;
        };
        if apps.iter().any(|a| a.name == name) {
            continue;
        }
        let unfocused = classify(&node, &rules, None);
        let focus = node.binary.as_deref().or(node.app_name.as_deref());
        let focused = classify(&node, &rules, focus);
        let route = match (unfocused, focused) {
            (Some(a), Some(b)) if a != b => Route::Focus,
            (Some(t), _) => Route::Track(t),
            (None, _) => continue,
        };
        apps.push(AudioApp {
            name,
            binary: node.binary.clone(),
            route,
        });
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    Ok(apps)
}

/// Run `pw-dump` and read the apps. An error says what to do.
pub fn detect(split: bool) -> Result<Vec<AudioApp>, String> {
    let out = Command::new("pw-dump")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run pw-dump ({e}). Install the PipeWire tools"))?;
    if !out.status.success() {
        return Err("pw-dump cannot reach PipeWire. Check that PipeWire runs".into());
    }
    parse(&String::from_utf8_lossy(&out.stdout), split)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u32, class: &str, name: &str, binary: &str) -> String {
        format!(
            r#"{{"id":{id},"type":"PipeWire:Interface:Node","info":{{"props":{{
            "media.class":"{class}","object.serial":{id},"application.name":"{name}",
            "application.process.binary":"{binary}"}}}}}}"#
        )
    }

    #[test]
    fn reads_apps_and_routes_them() {
        let json = format!(
            "[{},{},{},{},{},{{\"id\":0,\"type\":\"PipeWire:Interface:Core\"}}]",
            node(40, "Stream/Output/Audio", "Firefox", "firefox"),
            node(41, "Stream/Output/Audio", "WEBRTC VoiceEngine", "Discord"),
            node(42, "Stream/Output/Audio", "Counter-Strike 2", "cs2"),
            node(43, "Stream/Output/Audio", "Firefox", "firefox"),
            node(44, "Audio/Source", "mic", "mic"),
        );
        let apps = parse(&json, true).unwrap();
        let got: Vec<(&str, Route)> = apps.iter().map(|a| (a.name.as_str(), a.route)).collect();
        assert_eq!(
            got,
            [
                ("Counter-Strike 2", Route::Focus),
                ("Firefox", Route::Track(Track::Background)),
                ("WEBRTC VoiceEngine", Route::Track(Track::Comms)),
            ]
        );
        // Without the split every app goes to Game.
        let apps = parse(&json, false).unwrap();
        assert!(apps.iter().all(|a| a.route == Route::Track(Track::Game)));
    }

    #[test]
    fn bad_json_is_an_error() {
        assert!(parse("not json", true).is_err());
        assert_eq!(parse("[]", true).unwrap(), []);
    }
}
