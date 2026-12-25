# OctoGram release notes

## 0.5.0

- Register [Applications](applications.md) locally and choose the actions
  and chats each one can access. Pairing is optional and requires managed mode.
  Choose public registration, pre-approved device keys or an [OAuth gate](oidc.md#require-oauth-approval-for-application-pairing).
- Let people sign in to existing Telegram accounts by QR code or phone.
  Clients present the prompts and collect consent. OctoGram keeps the Telegram
  credentials and session on the server.
- Use the existing REST routes with per-device proof of key possession and
  rotating credentials. Revoke one device without signing out the other devices.
- Offer signed event notifications to operator-approved HTTPS receivers.
  The client can opt in when pairing. Existing live event streams remain available.
- Report visible messages through `POST /v1/chats/{id}/viewed` with
  `messages:read` and `messages:view`. Existing 0.4.0 tokens keep their original
  scopes, including tokens issued with `--all-scopes`. Grant the new scope
  explicitly to enable view reporting.

## 0.4.0

- Run [multiple accounts](managed.md) on one port in a single container or
  systemd service. Each account has a dedicated TDLib process, local grants,
  media links and webhook queue. Add, inspect, restart or disable it from the CLI.
- Import individual session packages from local files or HTTPS. Keep using
  existing single-account installations without changing their configuration.
- Protect active databases during import and logout. Finish interrupted cleanup
  without deleting other accounts. Verify recovery after a worker crash and
  run the two-user Telegram suite through the shared listener.
- Pull the same tested Linux amd64 image from [Docker Hub](https://hub.docker.com/r/octoleo/octogram)
  or GHCR. Both publish `0.4.0`, `v0.4.0` and `latest`.

## 0.3.1

- Create a [single-account session package](sessions.md) at a trusted terminal.
  Start OctoGram from a local archive or a direct HTTPS URL and a separate key file.
  Further starts use the persistent account, including after a container replacement.
- Run the [Docker image](docker.md) with a minimal Debian 13 runtime and native
  `octogram healthcheck`. Choose a named volume or a private host directory.
  Each account can run in its own Compose project.
- Install from the signed [Debian 13 and Ubuntu feeds](apt.md), an
  [Arch Linux package or AppImage](linux.md), or a standalone tarball.
  GitHub Releases include checksums for each format.

## 0.3.0

A service can now deliver Telegram changes to your backend, publish structured
messages and run alongside other Telegram accounts on the same host. The REST
API stays under `/v1`.

- **Account isolation.** Each [named account](operations.md#named-encrypted-accounts)
  has its own encrypted storage, process, grants and listener. Startup checks
  the active Telegram session before accepting requests or delivering events.
  Confirmed logout triggers [local cleanup](operations.md#when-telegram-revokes-a-device).
- **Webhook delivery.** Configure multiple [receivers](webhooks.md) per chat,
  choose IDs or full messages, and subscribe separately to filtered account
  updates. Signed deliveries have stable IDs and persist across restarts.
  Deduplicate retries and reconcile history when the receiver reports a gap.
- **Publishing.** Send [structured posts](publishing.md), buttons, polls,
  albums and forwards. Use a separately configured bot for callback buttons.
  Check the returned Telegram IDs before recording a send as complete.
- **TDLib client access.** Inspect the catalog with `octogram capabilities`.
  The [client bridge](bridge.md) requires explicit `tdlib:client` and all
  chats. Creating or upgrading chats also requires `chats:create`.
  Individual REST permissions remain available for narrower integrations.
- **Request limits.** A busy client may receive HTTP 429. Honor `Retry-After`
  and check [proxy and rate settings](permissions.md#request-limits) before
  exposing the listener to multiple consumers.
- **Release checks.** [LiveTest](live-test.md) runs two real Telegram users
  against the packaged CLI and API before staging a release. It exercises
  signed webhook retry after restart, message and media delivery, polls,
  access checks and temporary chat administration.
