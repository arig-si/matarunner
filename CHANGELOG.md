# Changelog

All notable changes to matarunner are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). All Matara components share one version number; a summary for each Matara release is in [matara-ce](https://github.com/arig-si/matara-ce/blob/main/CHANGELOG.md).

## [Unreleased]

### Added

- Publish an image for every commit on main (#14)

### Changed

- **Upgrade Matara with matarunner.** Read the Station, its Revision and Floor, and its handoff destinations from their own Runner API routes, and take the unread inbox from the wake stream, now that Matara's Work Item read no longer composes them (#27)
- **Upgrade Matara with matarunner.** Call the Worker API under `/worker/v1` and wake under the Runner API (#23)
- **Upgrade Matara with matarunner.** Read launch data under `/runtime/v1/runner` (#22)
- **Upgrade Matara with matarunner.** Report on the Run under `/runtime/v1/runner` (#21)
- **Upgrade Matara with matarunner.** Send the Run on Approval Request calls, now that the runner token names the Runner and not a Run (#20)
- Hold turns while the Work Item is paused, without Matara's Wanted (#18)
- Hold turns while Matara's Wanted for the Work Item is `idle` for the `budget`, read from the agent view and woken by the wake's `wanted` event, instead of while the Work Item's own state is `paused`; this also holds them while a Work Item above it is paused
- Say user instead of person in the README and CONTRIBUTING, following Matara's rename (#16)
- Drop the approval claim; Matara fences approvals by Run (#15)
- Station prompts call a question or direction sent with `ask` an Ask. (#12)

### Fixed

- The runner waits while its Work Item is paused before starting any turn, including after a restart or retry. (#13)

## [0.3.0] - 2026-12-01

### Added

- Local harnesses get the Station's MCP servers, reached through Matara. (#2)
- Station setup scripts run before the harness starts. Assignments written to `MATARA_ENV_FILE` reach the harness and its shells. (#6)
- `MATARA_REVISION`, the Floor Revision number, is set in the Station environment. (#7)

### Changed

- **Upgrade matara-docker and the matarunner image together.** Runners are now launched with `MATARA_…` variables. If old and new are mixed, Station containers exit at start. (#6)
- Saved transcripts hold one line per finished agent message or thought, not one per streamed piece. (#8)
- **Station images no longer need the runner inside them.** matara-docker copies the runner and its harness adapters from the installed matarunner image into a volume, mounts it read-only at `/opt/matara` in every Station container and starts the runner itself. The image's ENTRYPOINT and CMD do not run, and volumes cover the image's files at `/home/matarunner` and `/work`, so put initialization and service startup in the Station setup script. Images built on an older matarunner image keep working. The runner checks that the Station image can run it before setup starts. Ship matarunner and matara-docker from the same release. (#10)

## [0.2.0] - 2026-12-01

Changes up to this version are not listed here.
