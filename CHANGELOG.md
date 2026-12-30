# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.2.0] - 2026-12-30

### Upgrading from 0.1.1

- Database migrations run at startup. Back up the database first.
- Building from source now needs FFmpeg 8.0. Install with `cargo install --locked`.
- Forward targets must be `rtmp://` or `rtmps://` URLs that resolve to public addresses. Others are refused. Run `forward-audit` to list stored targets that no longer pass.
- The default "Watch live on https://zap.stream/..." alt tag is gone. Set `overseer.client-url` to keep an alt tag with a link.
- The RTMP listener accepts at most 256 connections at once.
- A NIP-98 `payload` tag, when present, must match the request body.

### Fixed

- An RTMP publisher that sends audio between the chunks of a video message no longer crashes the server, and a panic in one stream ends only that stream.
- HLS plays in AVPlayer and ExoPlayer: byte ranges, blocking reloads, segment timing, keyframe placement, H.264 level and audio bitrate in the master playlist were all corrected.
- The end of a stream is no longer lost on shutdown, and clients never read a half written playlist.
- Frames are dropped, with a summary in the log, when encoding falls behind, instead of memory growing until the server is killed.
- Video timestamps stay even, and large timestamp jumps from a publisher no longer produce huge segments.
- RTMP forwarding reconnects after a broken pipe. A refused or failed SRT connection no longer stops the SRT listener.
- Payments that settled while the NWC wallet was unreachable are found and credited. `zap-stream --reconcile-payments` does this once and exits.
- Fixed billing counter overwrites, an NWC auto top up race that could block top ups, and the `admin_pubkey` bootstrap.
- Viewer counts update the Nostr event again, and games with no cover or genres no longer fail to load.

### Security

- Path traversal in HLS variant and segment paths is rejected.
- NIP-98 request bodies and query strings are verified, and zap requests are validated with LUD-06 amount limits.
- Forward targets cannot point at local or private addresses, and the checked address is the one connected to.

### Added

- Low latency HLS is now switched on, and fMP4 output serves audio as a shared rendition. Audio only segments are not billed.
- Cloudflare backend: `zap-stream-external` serves the same API with Cloudflare Stream doing the ingest. See docs/CLOUDFLARE_BACKEND.md.
- Planned streams on custom stream keys: `status`, `starts` and `ends` on `POST /api/v1/keys` and `PATCH /api/v1/event`. `GET /api/v1/keys` returns each key's stream event.
- Pinned chat message through `PATCH /api/v1/event`.
- Admin API: get one user, list payments, payment summary and balance offsets.
- `import-tool` merges user data from another instance.
- Payment gateway backend: `payments: gateway` takes top ups through a hosted payment gateway, settles them by signed webhook at `/api/v1/gateway/webhook` with idempotent crediting, and reconciles lost webhooks with a poller. Zaps need a separate `zaps:` node backend. See docs/GATEWAY.md.
- `GET /api/v1/topup` returns an extra `pay_url` field when the gateway backend is used.

### Changed

- Going live on a custom stream key sets the stream's start time to now.
- A missing HLS playlist returns 404.
- `twitch` and `overseer.blossom` can be left out of the config.
- Docker images are built from `Cargo.lock`, with native arm64 builds.
- The project is licensed GPL-3.0-or-later.

## [0.1.1] - 2026-01-12

### What’s New

- Administrators can now turn off stream forwarding and adjust user credit balances, even into negative values.
- Faster game information loading thanks to cached IGDB calls, and added game summaries.
- New configuration options for developers and a new API for games data.
- The system now runs pipelines on multiple threads for better performance and provides metrics for monitoring.
- Added testing utilities for the MoQ streaming protocol.

### Improvements

- Better handling of invoice processing failures.
- More stable streaming pipeline with automatic scaler activation and lower‑bitrate fallback.
- Sensitive URLs are no longer logged in full.
- Streams now end cleanly and forward API paths are compatible with older versions.
- Various internal updates to keep dependencies current and documentation up‑to‑date.

### Bug Fixes

- Fixed issues causing crashes in recorder and RTMP forwarding.
- Resolved problems with stream key handling, balance calculations, and metrics cleanup.
- Corrected encoding settings and ensured proper video scaling.

### Maintenance

- Updated version numbers and dependency upgrades.

## [0.1.0] - 2025-12-05

### Added

- Media over QUIC (MoQ) egress support with H264, H265, VP8, VP9 video and AAC/Opus audio codecs (#37)
- Multi-track streaming configuration API (`POST /api/v1/multi-track-config`) for OBS auto-configuration
- Hardware encoder support in multi-track config: NVENC, VAAPI, QSV with automatic fallback
- Frame reorder buffer for proper B-frame handling before encoding
- Admin endpoint to retrieve pipeline logs (`GET /api/v1/admin/pipeline-log/{stream_id}`) (#46)
- Redis-based viewer tracking with sorted sets for scalability
- Per-stream pipeline.log for detailed debug output
- Configurable minimum stream event update rate
- `get_user_live_streams` database method for retrieving active streams

### Changed

- Refactored `EndpointConfigEngine` for variant generation with deduplication across egress types
- Account balance now returned as `i64` to support negative balances (#40)
- Thumbnail generation uses time-based interval (5 minutes) instead of frame count
- Encoder settings now configured by egress requirements via `EncoderParam` enum
- `VideoVariant` and `AudioVariant` use `apply_params()` for configuration
- `StreamManager` supports Redis for distributed viewer tracking
- Switched to NWC crate for Nostr Wallet Connect
- Upgraded ffmpeg-rs-raw dependency
- Docker image now uses Debian trixie slim runner
- User blocking immediately stops all active streams for blocked user (#47)
- Init segment writing now occurs at startup
- Withdrawal feature behind `withdrawal` feature flag

### Fixed

- Frame PTS mangling instead of packet PTS for proper timing (#39)
- Monotonic PTS values with offset tracking per stream
- Encoder timebase set to 90k tbn for consistent timing
- HLS variant encoding issues
- Multi-track encoder settings configuration
- NV12 pixel format usage with GPU encoding
- Color space/range included in video variant parameters
- Default FPS to 30 when not detected from source
- Keyframe flag checking for thumbnails in copy-only pipelines (#44)
- Thumbnail generation for copy-only streams
- Audio always transcoded for copy streams for compatibility
- Negative cost/duration value prevention with validation
- Memory leak in pipeline processing
- AVIO crash with additional logging (#50)
- Crypto provider setup for TLS connections (#49)
- History endpoint 500 error from payment_type type mismatch (#45)
- Negative balance return value (#40)
- Stream image set on new stream; thumb used as image when no image set
- Empty strings removed from stream metadata
- Init segment flags for proper playback

### Removed

- Idle mode from pipeline runner (streams now end cleanly on EOF)
- Circuit breaker logic for decode failures
- `Idle` state from `RunnerState` enum
- Apt cache from Docker image
