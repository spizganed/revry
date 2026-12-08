# ADR 003: MKV as default container

Status: accepted

## Context

The ring buffer flushes to disk while the system can crash or lose power. A clip holds video and several audio tracks.

## Decision

Save clips as MKV with Opus audio. The user can switch to fragmented MP4 or WebM. Export for sharing remuxes to MP4 with stream copy.

## Consequences

- A partial MKV file stays playable after a crash.
- Many audio tracks need no extra work.
- Trim and track mute use stream copy. They need no re-encode.
- Some players and sites need MP4. The export step covers this.
