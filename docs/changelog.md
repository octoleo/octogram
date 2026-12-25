# OctoGram release notes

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
