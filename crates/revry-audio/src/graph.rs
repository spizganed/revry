//! The audio part of the PipeWire graph, as plain data.
//!
//! The registry watcher feeds this state. `Graph::plan` turns it into the
//! list of nodes to capture. No PipeWire types appear here, so unit tests
//! cover it.

use std::collections::BTreeMap;

use crate::rules::{RoutingRules, Track, classify};

/// What kind of audio node this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// `media.class = Stream/Output/Audio`: the output of one app.
    AppOutput,
    /// `media.class = Audio/Source` (or `Audio/Source/Virtual`).
    Source { is_default: bool },
}

/// One audio node and the properties that the router uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    /// Global id. PipeWire can reuse it after the node goes away.
    pub id: u32,
    /// `object.serial`. PipeWire never reuses it. Capture targets use it.
    pub serial: u64,
    /// `node.name`.
    pub node_name: String,
    pub kind: NodeKind,
    /// `application.name`.
    pub app_name: Option<String>,
    /// `application.process.binary`.
    pub binary: Option<String>,
}

impl NodeInfo {
    /// Build a node from its properties. Returns `None` for a node that is
    /// not an app output stream or a source, or that has no serial.
    pub fn from_props<'a>(id: u32, get: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        let kind = match get("media.class")? {
            "Stream/Output/Audio" => NodeKind::AppOutput,
            "Audio/Source" | "Audio/Source/Virtual" => NodeKind::Source { is_default: false },
            _ => return None,
        };
        Some(Self {
            id,
            serial: get("object.serial")?.parse().ok()?,
            node_name: get("node.name").unwrap_or_default().to_string(),
            kind,
            app_name: get("application.name").map(str::to_string),
            binary: get("application.process.binary").map(str::to_string),
        })
    }
}

/// Get the node name from the value of the `default.audio.source`
/// metadata key. The value is JSON: `{ "name": "alsa_input.usb-..." }`.
pub fn parse_default_source(value: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(value).ok()?;
    v.get("name")?.as_str().map(str::to_string)
}

/// One node to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTarget {
    pub id: u32,
    pub serial: u64,
    pub track: Track,
}

/// Audio nodes and the default source.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    nodes: BTreeMap<u32, NodeInfo>,
    default_source: Option<String>,
}

impl Graph {
    /// Add a node or replace its properties.
    pub fn upsert(&mut self, node: NodeInfo) {
        self.nodes.insert(node.id, node);
    }

    /// Remove a global. Ids that are not audio nodes are ignored.
    pub fn remove(&mut self, id: u32) -> bool {
        self.nodes.remove(&id).is_some()
    }

    /// Set the `node.name` of the default source.
    pub fn set_default_source(&mut self, name: Option<String>) {
        self.default_source = name;
    }

    /// All nodes, with `is_default` set for the default source.
    pub fn nodes(&self) -> Vec<NodeInfo> {
        self.nodes
            .values()
            .map(|n| {
                let mut n = n.clone();
                if let NodeKind::Source { is_default } = &mut n.kind {
                    *is_default = self.default_source.as_deref() == Some(n.node_name.as_str());
                }
                n
            })
            .collect()
    }

    /// The nodes to capture now, sorted by id.
    pub fn plan(&self, rules: &RoutingRules, focused_app: Option<&str>) -> Vec<CaptureTarget> {
        self.nodes()
            .into_iter()
            .filter_map(|n| {
                classify(&n, rules, focused_app).map(|track| CaptureTarget {
                    id: n.id,
                    serial: n.serial,
                    track,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn node(id: u32, props: &[(&str, &str)]) -> Option<NodeInfo> {
        let m: HashMap<&str, &str> = props.iter().copied().collect();
        NodeInfo::from_props(id, |k| m.get(k).copied())
    }

    #[test]
    fn parses_props() {
        let n = node(
            40,
            &[
                ("media.class", "Stream/Output/Audio"),
                ("object.serial", "812"),
                ("application.name", "Firefox"),
                ("application.process.binary", "firefox"),
            ],
        )
        .unwrap();
        assert_eq!(n.serial, 812);
        assert_eq!(n.kind, NodeKind::AppOutput);
        assert_eq!(n.binary.as_deref(), Some("firefox"));
        // Sinks, input streams and nodes without a serial are skipped.
        assert!(node(1, &[("media.class", "Audio/Sink"), ("object.serial", "1")]).is_none());
        assert!(
            node(
                1,
                &[
                    ("media.class", "Stream/Input/Audio"),
                    ("object.serial", "1")
                ]
            )
            .is_none()
        );
        assert!(node(1, &[("media.class", "Stream/Output/Audio")]).is_none());
    }

    #[test]
    fn default_source_json() {
        assert_eq!(
            parse_default_source(r#"{ "name": "alsa_input.usb-mic" }"#).as_deref(),
            Some("alsa_input.usb-mic")
        );
        assert_eq!(parse_default_source("not json"), None);
    }

    #[test]
    fn plan_follows_default_source_and_removal() {
        let mut g = Graph::default();
        for (id, name) in [(5, "mic.a"), (6, "mic.b")] {
            g.upsert(
                node(
                    id,
                    &[
                        ("media.class", "Audio/Source"),
                        ("object.serial", &format!("{}", id + 100)),
                        ("node.name", name),
                    ],
                )
                .unwrap(),
            );
        }
        g.upsert(
            node(
                7,
                &[
                    ("media.class", "Stream/Output/Audio"),
                    ("object.serial", "107"),
                    ("application.process.binary", "discord"),
                ],
            )
            .unwrap(),
        );
        let r = RoutingRules::default();
        assert_eq!(
            g.plan(&r, None),
            vec![CaptureTarget {
                id: 7,
                serial: 107,
                track: Track::Comms
            }]
        );
        g.set_default_source(Some("mic.b".into()));
        let p = g.plan(&r, None);
        assert_eq!(
            p[0],
            CaptureTarget {
                id: 6,
                serial: 106,
                track: Track::Mic
            }
        );
        assert_eq!(p.len(), 2);
        assert!(g.remove(7));
        assert!(!g.remove(99));
        assert_eq!(g.plan(&r, None).len(), 1);
    }
}
