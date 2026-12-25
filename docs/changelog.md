# OctoGram release notes

## 0.3.0

A service can now deliver Telegram changes to your backend, publish structured
messages and run alongside other Telegram accounts on the same host. The REST
API stays under `/v1`. Existing installations need to replace their grants.

### Upgrading from 0.2.x

1. **Before installing 0.3.0**, run `octogram token list` as the service user
   with the old binary. For Compose, use `docker compose exec -T octogram octogram token list`.
   Record the active chat IDs, scopes, expiries and OIDC issuer/subject pairs
   privately. Plan a short interruption while you replace the grants.
2. Keep the same state directory, Telegram credentials and database key.
   Follow the [APT](apt.md#upgrade-or-remove) or [Compose](docker.md#back-up-and-upgrade)
   instructions. For a standalone installation, stop the service, replace the
   binary and bundled library together, run `octogram doctor` and restart.
   An authorized session can be reused. Selecting a new `--account` name
   would start a separate profile.
3. On first opening the grant database for a verified Telegram user,
   OctoGram disables grants without an `account_id`. They no longer appear
   in the account's token list. Recreate only the required
   [local grants](permissions.md#issue-a-read-only-feed-token) and
   [OIDC policies](oidc.md#authorize-a-read-only-feed). Replace each local
   bearer token in the consuming application. OIDC clients keep their
   provider credentials.
4. Check `/healthz`, review `octogram token list` for the correct account
   and try an authorized request from each consumer. Request fresh signed
   media links after restarting the service.

### What's new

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
