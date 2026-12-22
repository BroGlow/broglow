# Changelog

## Unreleased

- BroGlow and lamp firmware `2026.12.23.1` can reconnect faster over Bluetooth once the paired Mac has confirmed the lamp's services. BroGlow also refreshes services when macOS reports a change.
- A fading Bluetooth status stays dim when brightness increases during reconnection or a preview. It clears within ten seconds of the last status.
- Lamp updates skip matching versions and protect newer firmware from accidental downgrades. An intentional downgrade requires `broglow flash --force`.
- A USB refresh can no longer turn an **Update** click into **Flash new board**. The app offers this separate action only for a silent board. Ordinary updates stop on malformed replies or a changed lamp. The CLI still supports explicit recovery with `--force`.

## 1.6.1

- The macOS installer recognizes existing BroGlow bundles even when the system has reformatted their property lists.
- Failed Homebrew updates show the log location and a retry button.

## 1.6.0

- Added FreeHand session tracking on macOS and Linux and removed duplicate entries for turns hosted by T3 Code.
- Improved tracking of T3 Code approvals, Codex alerts and recent sessions, especially with large histories and linked machines.
- Made the tray and dashboard more responsive during session updates.
- Fixed firmware discovery for versioned Homebrew installs.

## 1.5.2

- Settled, archived, and deleted T3 Code threads disappear from BroGlow, including Recent Sessions, on both local and linked machines.
- Reopened threads can appear again. After unarchiving a thread, send a new message in T3 Code to bring it back into BroGlow.
- Snoozed T3 Code threads stay hidden and quiet until they wake or their snooze expires. A new local model-capacity failure can wake a thread and trigger the lamp alert.
- Linked threads can reappear automatically after a temporary peer lookup failure.

This update uses the same lamp firmware as v1.5.1.
