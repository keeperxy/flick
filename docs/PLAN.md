# Flick implementation plan

See the [user guide](USER_GUIDE.md) for shipped features and [validation](VALIDATION.md) for results by revision.

## Desktop acceptance

- Exercise sharing, downloading and playback through the GUI on each supported OS. Record native transfer CI results alongside the manual checks.
- Verify native resolution, audio sync, resizing, subtitles, paused seeking, fullscreen and sustained resource use on each video backend. Compare with [VLC](VLC_PARITY.md).
- Check screen-reader navigation on each platform with the native accessibility tools.
- Test rapid seeks, file replacement and subtitles during downloads. Use generated fixtures and explicit local peers.
- Play an unfinished remote download against a throttled loopback seed. Seek into missing pieces, check the buffering indicator, resume the seed and verify that playback continues. Disconnect and confirm the stream is released.
- Measure cache behavior on remote playback. Verify that authorization stays scoped to the paired server when changing media.
- Recheck search providers periodically and distinguish timeouts from empty results.
- Verify packaged playback, bundled dependencies and notices on each OS. Follow the [packaging guide](PACKAGING.md) for Developer ID signing, notarization and corresponding source obligations before distribution.

## Design constraints

Keep playback independent of transfers. The display, source and native APIs determine the resolution. Report allocation failures explicitly.

Keep remote downloads under server control. Moving active downloads between machines and transcoding incomplete files remain outside that workflow. See [remote libraries](REMOTE.md).

The desktop app remains the primary interface. The general [headless protocol](HEADLESS_PLAN.md) is deferred. See [IINA parity](IINA_PARITY.md) for individual feature decisions.
