# Repository instructions

- Do not use Claude for any task unless the user explicitly authorizes it.
- Keep playback and torrent transfers separate. Transfer tests must use generated local fixtures and explicit local peers, without public trackers or DHT.
- Record executed checks in `docs/VALIDATION.md`. Distinguish a passing backend test, a desktop build, and actual interactive playback.
- On Akira, sign `scripts/package-macos.sh` builds with the Apple Development identity in the logged-in GUI Terminal, started from SSH with `osascript -e 'tell application "Terminal" to do script "…"'`. Over plain SSH the login keychain is locked and `codesign` fails with `errSecInternalComponent`; do not ask for the keychain password or fall back to ad hoc signing. Install by copying the signed app next to `/Applications/Flick.app`, moving the old bundle to the Trash, and renaming the new one into place, without quitting Flick. See machine-orchestrator `hosts/akira.md` and `docs/akira-app-builds.md`.
