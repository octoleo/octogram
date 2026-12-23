# Running LiveTest in a workspace

Use the compiled OctoGram binary and its bundled TDLib on a Linux worker.
The test starts two processes on separate `127.0.0.1:0` listeners, checks
`/healthz`, issues short-lived API tokens through the CLI and makes HTTP
requests against both ports. A signed webhook receiver runs in the same
workspace on a private Unix socket. No public port, external test server
or CI-specific login is needed.

## Run the CLI and HTTP tests without Telegram

From the repository root, point the suite at an extracted package or an
installed executable. The examples use the Noble package in `dist/app`.
To obtain it, download the `octogram-ubuntu24.04-amd64` artifact from a
successful CI run on the reviewed commit. Unzip it into `dist`, then run

```bash
mkdir -p dist/app
(cd dist && sha256sum -c SHA256SUMS-ubuntu24.04 &&
    tar -xzf octogram_*_ubuntu24.04_amd64.tar.gz -C app)
dist/app/octogram doctor
bash tests/cli.sh dist/app/octogram
bash tests/live-workspace.sh dist/app/octogram
```

The first command checks the bundled TDLib. The two scripts use the real
binary, CLI, storage and HTTP listeners with a synthetic TDLib. The second
script checks both accounts, rejects invalid targets before writing, and
checks that a missing or wrong key cannot start a live run. CI runs these
checks on every pull request with no Telegram secrets. They need Bash, a C
compiler, jq, curl, PHP with cURL, Node.js 20.11+, util-linux, OpenSSL and GnuPG.

## Prepare the two real test accounts

1. Use two dedicated regular users A and B. Save each other as contacts,
   exchange one direct message each way and allow A to invite B.
2. Have A create a private channel and private supergroup. Add B to both as
   an ordinary subscriber or member. Keep exactly these two users. Allow
   members to post messages and polls. Disable content protection, automatic
   deletion and slow mode. Leave the username, location and linked discussion
   group unset.
3. After B joins, post a permanent message to each chat. Verify B can read
   both. The test determines the direct chat from the two Telegram user IDs.

## One-time setup

Use a trusted terminal with the binary, bundled TDLib, Bash, jq, OpenSSL
and GnuPG. Start from the repository root. Use a new output directory
outside the checkout on private storage.

```bash
bash scripts/live-setup.sh dist/app/octogram "$HOME/octogram-live"
```

The command starts two fresh OctoGram installations. Enter the application
ID and hash from [Telegram](https://my.telegram.org/apps) and finish both
ordinary TDLib sign-ins. Select the signed numeric channel and supergroup
IDs shown by the CLI. The setup encrypts the dedicated test installation
and target selection with GnuPG and removes its temporary directory.

- `live-test.tar.gpg` is the encrypted test data file. Supply it as a file
  in the workspace.
- `live-test.key` holds the generated key. Supply its value as the masked CI
  secret `OCTOGRAM_LIVE_KEY`. Keep this file outside the repository.

Together these inputs give control of both test accounts. Use only test
accounts, never production profiles. Keep the key separate from the
encrypted file. Never upload decrypted files, logs or keys as artifacts.
Only run reviewed code with the secret. Do not run two jobs against the
same accounts simultaneously.

## Run in any Linux workspace

Install Node.js 20.11+ (22 or later recommended), Bash, GnuPG, GNU tar
and coreutils. Pass the binary and encrypted file as arguments. For a
local run, read the key from the private output directory.

```bash
OCTOGRAM_LIVE_KEY=$(<"$HOME/octogram-live/live-test.key") \
    bash scripts/live-test.sh dist/app/octogram "$HOME/octogram-live/live-test.tar.gpg"
```

The runner verifies the encrypted input before extracting it into a fresh
private temporary directory. It starts the suite without inheriting the
key or other CI secrets. A run stops on an unconfirmed identity, missing
input or wrong target. On exit the runner removes the working state. Use
a disposable worker or protected temporary filesystem for sensitive data.
An abrupt machine failure can prevent cleanup.

## GitHub Actions

The [CI job](../.github/workflows/ci.yml) downloads and checks the Ubuntu
24.04 archive from the same run, then uses its executable directly.
The encrypted data file can exceed the size of one repository secret.

1. Prefer a private, direct HTTPS download of `live-test.tar.gpg`. Set its
   read-only URL as repository secret `OCTOGRAM_LIVE_FILE_URL`. The URL
   must return the file without redirects. If you already supply a file
   in the checkout using GitHub's [large secret pattern](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets#storing-large-secrets),
   omit the URL and place **only ciphertext** at `.github/live-test.tar.gpg`.
   Public Git history is permanent. Never commit the key.
2. Set `OCTOGRAM_LIVE_KEY` under **Settings → Secrets and variables →
   Actions → Repository secrets**. The GitHub CLI can read it from stdin.

   ```bash
   gh secret set OCTOGRAM_LIVE_KEY -R octoleo/octogram < "$HOME/octogram-live/live-test.key"
   ```

3. Choose **Actions → CI → Run workflow**, select the reviewed branch,
   enable **Run LiveTest** and leave publication disabled. For PR #4 use

   ```bash
   gh workflow run ci.yml -R octoleo/octogram \
       --ref feature/chat-webhooks-and-publishing -f live_test=true
   ```

The live step runs only on explicit dispatch or a planned release.
A release requires a successful live step before staging. A routine PR
never receives the key. The CLI issues fresh OctoGram grants for each run.
The encrypted test installation stays unchanged. Recreate it and rotate
its key if either user signs out or Telegram revokes authorization.

## What a live pass means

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

LiveTest removes its own messages and temporary chats. Telegram can limit
chat creation and invitations. A failed or interrupted run may leave
test content behind. Inspect only the dedicated chats for items starting
with `og-`. To retire the test installation, revoke both OctoGram devices
in Telegram and remove the key and encrypted input from CI.
