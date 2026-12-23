# LiveTest on GitHub

LiveTest uses two real, consenting Telegram test users. A GitHub-hosted Actions
job checks the Noble archive from its own CI run, then starts the test in a
dedicated GitHub Codespace using [GitHub CLI over SSH](https://cli.github.com/manual/gh_codespace_ssh).
Both OctoGram processes and the signed webhook receiver run together inside
that Codespace. You don't need a public endpoint, a self-hosted Actions runner
or a separate server. Codespaces usage and storage may be billed.

TDLib owns each persistent login. The test runs the installed client with its
own state directory. No session export, Telegram sign-in challenge, database
key or account archive enters Actions. Keep the Codespace private. Access to
its terminal is equivalent to access to both logged-in devices.

## Prepare the two test accounts

1. Use **two dedicated regular users**, A and B. Keep real conversations out
   of these accounts. Save each other as contacts, exchange one private
   message each way and allow A to add B to groups and channels.
2. As A, create a **private channel** and a **private supergroup**. Add B
   as a subscriber and ordinary member. Allow members to post messages and polls.
   The fixture requires exactly two test users with no linked discussion group. Both must be
   present. Avoid public usernames, locations, content protection, automatic
   deletion and slow mode. Leave ordinary members able to post in the group.
3. After B joins, send a permanent seed message to each target. Verify B can
   see both. Keep those messages in place. The direct chat is determined from
   the two verified user IDs.

Each run posts and removes its own test data. It also creates a temporary
supergroup and channel, renames each, adds B, verifies membership and
deletes those new chats. Telegram limits creation and invitations. Avoid
frequent runs and allow time for any Telegram restriction to clear.

## Sign in once on GitHub

Create a dedicated Linux amd64 Codespace from a reviewed commit of this
repository. Use Ubuntu 24.04 or newer with the default Codespaces SSH server,
Bash, jq, flock and Node.js 22+ on the noninteractive PATH. Keep all forwarded
ports private. Use a dedicated GitHub identity with access only to this test
environment. Keep the two Telegram accounts separate from that identity.

From the **private Codespace terminal**, check out the reviewed source and
install the OctoGram binary and bundled TDLib from the successful CI run.
The following commands select the exact Git commit currently checked out.

```bash
set -euo pipefail
umask 077
run=$(gh run list -R octoleo/octogram --workflow ci.yml --commit "$(git rev-parse HEAD)" \
    --status success --limit 1 --json databaseId --jq '.[0].databaseId')
[[ $run =~ ^[0-9]+$ ]]
dest=$(mktemp -d)
gh run download "$run" -R octoleo/octogram -n octogram-ubuntu24.04-amd64 -D "$dest"
(cd "$dest" && sha256sum -c SHA256SUMS-ubuntu24.04 && tar -xzf octogram_*_ubuntu24.04_amd64.tar.gz)
bash scripts/live-setup.sh "$dest/octogram"
```

Enter the application ID and hash from [Telegram](https://my.telegram.org/apps)
and complete each ordinary Telegram sign-in in the private terminal. Select
the signed numeric TDLib IDs of the channel and group from the lists. Verify
the IDs before proceeding. The setup writes dedicated state in
`~/.local/state/octogram-live/a` and `b`, with target selection in
`targets.json`. The regular TDLib databases are encrypted. This fixture
uses separate single-account directories and requires private protected
storage for local files, including keys, downloaded media and the queue.
The suite replaces B's webhook configuration. Never reuse a production state
directory. A rebuild, deletion, inactivity timeout or device revocation can
require signing in again.

## Configure the GitHub environment

In [Settings → Environments](https://github.com/octoleo/octogram/settings/environments)
create **telegram-live**. Require trusted reviewers and restrict deployments
to `main` and, during review, `feature/chat-webhooks-and-publishing`.
Review the exact workflow, harness and candidate commit before approval.
Never approve a revision you do not trust with the test accounts.

| Environment setting | Value |
| --- | --- |
| Variable `LIVE_CODESPACE` | Exact Codespace name, available as `$CODESPACE_NAME` in its terminal |
| Secret `LIVE_CODESPACE_TOKEN` | Expiring GitHub credential of the Codespace owner authorized for GitHub CLI Codespaces SSH. A classic token uses the `codespace` scope. Avoid additional scopes. |

This credential permits remote commands in the owner's Codespaces. Limit
that identity to the dedicated Codespace, keep its credential in the
protected environment and revoke it when testing ends. Do not put it in
repository variables, the repository itself or a test report. Start the
Codespace and check that an SSH shell finds Node.js and the two private
directories before the first run.

## Run and interpret

Use **Actions → CI → Run workflow** on the reviewed branch. Enable **Run
LiveTest** and leave both publication options disabled. The equivalent
manual dispatch for this PR is

```bash
gh workflow run ci.yml -R octoleo/octogram \
    --ref feature/chat-webhooks-and-publishing -f live_test=true
```

Ordinary pull request checks never receive the environment credential.
A release from main must pass LiveTest before staging or publication.
The same workflow run supplies the candidate archive and its checksums.
The recorded digest identifies the tested Linux amd64 archive. A
crates.io-only retry still requires an already published matching release.

| Exercise | Evidence required |
| --- | --- |
| Authorization | Two different pinned users, independent listeners, ownership checks, narrow grant denials and cross-account denial |
| Recovery | B returns 503 for a signed delivery, restarts with the delivery pending, then receives the same body and delivery ID |
| Delivery | Both an event-only and a full notification plus an account update, HMAC verification, edit and delete notifications |
| Messages | Both users see existing history, independent reads confirm the channel, supergroup and two-way private message lifecycle, group SSE and a poll vote and closure |
| Media and forwarding | Forwarded text is observed by B, uploaded bytes match B's temporary signed download |
| Administration | New group and channel, updated titles and descriptions, invitation and membership verification, denied administration by B and cleanup |

A pass covers these scenarios. It does not certify every TDLib method,
Telegram account entitlement, bot, device, third-party webhook service or
network condition. The CLI catalog reports policy, independently of live
coverage. Never log a Telegram response to diagnose a public CI failure.
Check the failing phase and inspect only the disposable accounts in private.

The suite uses temporary grants, serialized execution and best-effort cleanup
on failure. A lost connection, interrupted creation or a hard process kill may
leave data behind. Inspect the dedicated chats and remove only test objects
whose names start with `og-`. Check for remaining test processes and grants
before another run. To retire the fixture, terminate its two Telegram devices,
delete the Codespace and revoke the GitHub test credential.
