# Changelog

All notable user-facing changes to this project are documented in this file.

## [0.5.1] - 2026-12-18

### Changed
- Standardized outbound HTTP identity to `cyanrip-rs/<version> (https://github.com/ibiscum/cyanrip-rs)` for metadata-related services.
- Updated dependencies:
  - `reqwest` to `0.13.5` (with `rustls` feature)
  - `musicbrainz_rs` to `0.15.0`

### Fixed
- Restored normal rip startup behavior for CDDA-enabled runs after recent metadata/rate-limit work.
- Hardened MusicBrainz client behavior:
  - explicit redirect/retry control
  - 429/502/503 backoff with `Retry-After` support
  - pacing for MusicBrainz-hosted request paths
- Extended Cover Art's MusicBrainz redirect handling to also retry transient HTTP `502 Bad Gateway` responses (in addition to `429`/`503`).
- Added persistent MusicBrainz DiscID metadata caching with robust locking/pruning and graceful fallback when cache I/O fails.

### Tests
- Added regression coverage for:
  - 429 retry handling
  - 502 retry handling
  - Cover Art MusicBrainz retry-status classification including 502
  - cache reuse
  - expired-cache refresh
  - oversized-cache pruning
