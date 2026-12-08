# ADR 001: Split daemon and UI

Status: accepted

## Context

Revry runs all day. The GUI is needed only to edit clips and change settings.

## Decision

Two processes. `revry-daemon` is headless and always on. `revry-ui` starts on demand and exits when the window closes. `revry-cli` is a small client for the daemon.

## Consequences

- The idle cost of the GUI is zero.
- A GUI crash does not stop recording.
- The processes need an IPC protocol. Its types live in `revry-core`.
